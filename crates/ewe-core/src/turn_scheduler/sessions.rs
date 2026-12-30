use super::*;

/// Only Open authorizes an external write. Once claimed, even a transport
/// timeout or a new control generation can only lead to a receipt lookup.
pub enum SessionStep {
    Idle,
    Open(Uuid),
    Query(Uuid),
    Bound(Target),
    Blocked(String),
}

pub struct PendingThread {
    pub thread_id: Uuid,
    pub spec: SessionSpec,
    /// Only query or cancel existing operations; no new Session or Start is needed.
    pub recovering: bool,
    pub cancel_due: bool,
    pub retry_ms: Option<i64>,
}

impl TurnScheduler {
    pub(super) fn check_delivery(&self, delivery: Delivery) -> Result<()> {
        ensure!(
            delivery.domain_id == self.domain_id
                && delivery.runtime_id == self.runtime_id
                && self
                    .control_generation
                    .is_none_or(|g| g == delivery.control_generation)
                && valid_id(delivery.window_id),
            "invalid delivery scope"
        );
        Ok(())
    }

    pub fn matches_spec(&self, thread: Uuid, spec: &SessionSpec) -> Result<bool> {
        Ok(self
            .db
            .prepare("SELECT 1 FROM threads WHERE id=? AND spec=?")?
            .exists(params![thread, serde_json::to_string(spec)?])?)
    }

    pub fn active_limit(&self) -> usize {
        self.active_limit as usize
    }

    /// Inventory for recovery, not an authorization to open or resume a Session.
    pub fn pending_threads(&self) -> Result<Vec<PendingThread>> {
        let mut stmt = self.db.prepare(
            "SELECT id,spec, (EXISTS (SELECT 1 FROM runs r JOIN turns e ON e.run_id=r.id
                                    WHERE r.thread_id=t.id AND e.settled=0)
                 OR (target IS NULL AND EXISTS (SELECT 1 FROM operations WHERE thread_id=t.id AND kind='open' AND NOT retired))) AS recovering,
                 EXISTS (SELECT 1 FROM runs r JOIN turns e ON e.run_id=r.id JOIN operations c ON c.id=e.cancel_id
                         WHERE r.thread_id=t.id AND e.settled=0 AND c.delivery IS NULL) AS cancel_due,
                 (SELECT retry_ms FROM ready_starts r WHERE r.thread_id=t.id ORDER BY r.seq LIMIT 1) AS retry_ms
             FROM threads t WHERE open_error IS NULL AND NOT EXISTS
                 (SELECT 1 FROM operations WHERE thread_id=t.id AND kind='close' AND result IS NULL)
                 AND (recovering OR ((SELECT count(*) FROM turns WHERE settled=0)<?
                      AND EXISTS (SELECT 1 FROM ready_starts r WHERE r.thread_id=t.id)))
             ORDER BY cancel_due DESC, t.dispatch_ticket, t.rowid")?;
        let mut rows = stmt.query([self.active_limit])?;
        let mut pending = Vec::new();
        while let Some(row) = rows.next()? {
            pending.push(PendingThread {
                thread_id: row.get(0)?,
                spec: serde_json::from_str(&row.get::<_, String>(1)?)?,
                recovering: row.get(2)?,
                cancel_due: row.get(3)?,
                retry_ms: row.get(4)?,
            });
        }
        Ok(pending)
    }

    pub fn session_step(
        &mut self,
        thread: Uuid,
        spec: &SessionSpec,
        delivery: Delivery,
        allow_open: bool,
    ) -> Result<SessionStep> {
        self.check_delivery(delivery)?;
        let active_limit = self.active_limit;
        self.write(|tx| {
            let row = tx.query_row(
                "SELECT t.target,t.open_error,o.id FROM threads t LEFT JOIN operations o ON o.thread_id=t.id AND o.kind='open' AND NOT o.retired
                 WHERE t.id=? AND t.spec=?", params![thread,serde_json::to_string(spec)?],
                |r| Ok((r.get::<_,Option<String>>(0)?,r.get::<_,Option<String>>(1)?,r.get::<_,Option<Uuid>>(2)?)),
            ).optional()?;
            let Some((target, error, open)) = row else { anyhow::bail!("session target changed"); };
            if let Some(error) = error { return Ok(SessionStep::Blocked(error)); }
            if let Some(target) = target {
                if maintenance::closing(tx,thread)? { return Ok(SessionStep::Idle); }
                if allow_open && handoff::close_old(tx,thread)? {return Ok(SessionStep::Idle);}
                return Ok(SessionStep::Bound(serde_json::from_str(&target)?));
            }
            if let Some(open) = open { return Ok(SessionStep::Query(open)); }
            let Some(admission::Candidate {run, first, blocked: None, ..}) = admission::candidate(tx,thread,active_limit)?
                else {return Ok(SessionStep::Idle)};
            ensure!(allow_open, "Worker cannot open the requested Session");
            let open = new_id()?;
            tx.execute("INSERT INTO operations(id,thread_id,kind,delivery,run_id) VALUES(?,?,'open',?,?)",
                params![open,thread,serde_json::to_string(&delivery)?,run])?;
            if !first {
                ensure!(tx.execute("UPDATE checkpoints SET open_id=? WHERE turn_id=(SELECT turn_id FROM pending_rotations WHERE run_id=?)",
                    [open,run])?==1, "missing rotation checkpoint");
            }
            // The root keeps its place until Start; otherwise a one-slot Worker
            // would open every queued Session before sending its first prompt.
            advance(tx)?;
            Ok(SessionStep::Open(open))
        })
    }

    /// The bridge must check the effective profile, cwd, access and health first.
    /// Bind only the matching receipt; never infer success from a Session list.
    pub fn record_open(
        &mut self,
        domain: Uuid,
        operation: Uuid,
        spec: &SessionSpec,
        outcome: Result<(Uuid, u64), &str>,
    ) -> Result<()> {
        ensure!(domain == self.domain_id, "wrong domain");
        self.write(|tx| {
            let row = tx.query_row(
                "SELECT t.id,t.target,t.open_error FROM threads t JOIN operations o ON o.thread_id=t.id
                 WHERE o.kind='open' AND NOT o.retired AND o.id=? AND t.spec=?", params![operation,serde_json::to_string(spec)?],
                |r| Ok((r.get::<_,Uuid>(0)?,r.get::<_,Option<String>>(1)?,r.get::<_,Option<String>>(2)?)),
            ).optional()?;
            let Some((thread, bound, rejected)) = row else { anyhow::bail!("unknown session open"); };
            let (session, target, error) = match outcome {
                Ok((session_id, binding_generation)) => {
                    ensure!(valid_id(session_id), "invalid session id");
                    let target = Target { spec: spec.clone(), session_id, binding_generation };
                    (Some(session_id), Some(serde_json::to_string(&target)?), None)
                }
                Err(reason) => (None, None, Some(reason)),
            };
            if bound.is_some() || rejected.is_some() {
                ensure!(bound == target && rejected.as_deref() == error, "conflicting session receipt");
                return Ok(());
            }
            let updated = tx.execute(
                "UPDATE threads SET session_id=?1,target=?2,open_error=?3 WHERE id=?4
                 AND NOT EXISTS (SELECT 1 FROM threads WHERE session_id=?1)", params![session,target,error,thread])?;
            ensure!(updated == 1, "session already bound");
            tx.execute("DELETE FROM rechecks WHERE operation_id=?", [operation])?;
            if let Some(id)=session {handoff::bind(tx, operation, id)?;}
            if error.is_some() { queue_changed(tx,thread)?; }
            maintenance::ack(tx,operation)?;
            maintenance::close_unused(tx,thread)?;
            advance(tx)?;
            Ok(())
        })
    }

    pub fn active_start(&self, thread: Uuid) -> Result<Option<Uuid>> {
        Ok(self
            .db
            .query_row(
                "SELECT e.start_id FROM runs r JOIN turns e ON e.run_id=r.id
             WHERE r.thread_id=? AND e.settled=0",
                [thread],
                |r| r.get(0),
            )
            .optional()?)
    }
}
