//! Cleanup writes are claimed once. A lost response can only schedule a read of the same ID.
use super::*;

pub enum MaintenanceKind {
    Ack(Uuid),
    Close(Target),
    Cancel(Uuid),
}

pub struct Maintenance {
    pub thread_id: Uuid,
    pub operation_id: Uuid,
    pub spec: SessionSpec,
    pub kind: MaintenanceKind,
    pub query: bool,
    pub recheck: Option<Recheck>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelDisposition {
    Prevented,
    Requested,
    AlreadyFinished,
}

pub enum MaintenanceResult {
    Acknowledged,
    Closed,
    Cancelled(Uuid, CancelDisposition),
    Rejected,
}

pub(super) fn ack(tx: &Transaction<'_>, op: Uuid) -> Result<()> {
    tx.execute("INSERT INTO operations(id,thread_id,kind,target_id)
        SELECT ?,coalesce(o.thread_id,r.thread_id),'ack',o.id FROM operations o LEFT JOIN runs r ON r.id=o.run_id
        WHERE o.id=? AND o.kind<>'ack' AND (o.delivery IS NOT NULL OR o.emergency_start_id IS NOT NULL)
        ON CONFLICT(kind,target_id) DO NOTHING",
        [new_id()?,op])?;
    Ok(())
}

pub(super) fn closing(tx: &Transaction<'_>, thread: Uuid) -> Result<bool> {
    Ok(tx
        .prepare("SELECT 1 FROM operations WHERE kind='close' AND thread_id=? AND result IS NULL")?
        .exists([thread])?)
}

/// Stop may commit on either side of the Open receipt. Never close a reused Session.
pub(super) fn close_unused(tx: &Transaction<'_>, thread: Uuid) -> Result<()> {
    tx.execute("INSERT INTO operations(id,thread_id,kind,target_id)
        SELECT ?,t.id,'close',o.id FROM threads t JOIN operations o ON o.thread_id=t.id
        JOIN runs r ON r.id=o.run_id WHERE t.id=? AND t.target IS NOT NULL AND o.kind='open'
        AND NOT o.retired AND r.state='stopped' AND (NOT EXISTS(SELECT 1 FROM turns WHERE run_id=r.id)
            OR EXISTS(SELECT 1 FROM checkpoints c WHERE c.open_id=o.id AND c.resume_start IS NULL))
        ON CONFLICT(kind,target_id) DO NOTHING",[new_id()?,thread])?;
    Ok(())
}

impl TurnScheduler {
    pub fn pending_maintenance(&self) -> Result<Vec<Maintenance>> {
        let mut stmt=self.db.prepare("SELECT t.id,t.spec,o.id,o.kind,o.delivery IS NOT NULL,o.target_id,t.target,e.start_id
            FROM dispatchable_maintenance o LEFT JOIN runs r ON r.id=o.run_id JOIN threads t ON t.id=coalesce(o.thread_id,r.thread_id)
            LEFT JOIN turns e ON e.cancel_id=o.id ORDER BY o.kind='ack',o.claim_seq")?;
        let mut rows = stmt.query([])?;
        let mut pending = Vec::new();
        while let Some(r) = rows.next()? {
            let thread_id = r.get(0)?;
            let operation_id = r.get(2)?;
            pending.push(Maintenance {
                thread_id,
                operation_id,
                spec: serde_json::from_str(&r.get::<_, String>(1)?)?,
                kind: match r.get::<_, String>(3)?.as_str() {
                    "ack" => MaintenanceKind::Ack(r.get(5)?),
                    "close" => {
                        MaintenanceKind::Close(serde_json::from_str(&r.get::<_, String>(6)?)?)
                    }
                    "cancel" => MaintenanceKind::Cancel(r.get(7)?),
                    _ => unreachable!(),
                },
                query: r.get(4)?,
                recheck: self.operation_check(thread_id, Some(operation_id))?,
            });
        }
        Ok(pending)
    }

    pub fn claim_maintenance(&mut self, op: Uuid, delivery: Delivery) -> Result<bool> {
        self.check_delivery(delivery)?;
        self.write(|tx| Ok(tx.execute("UPDATE operations SET delivery=? WHERE id=? AND delivery IS NULL
            AND EXISTS (SELECT 1 FROM dispatchable_maintenance WHERE id=operations.id AND kind IN ('ack','close'))",
            params![serde_json::to_string(&delivery)?,op])?==1))
    }

    pub fn record_maintenance(
        &mut self,
        domain: Uuid,
        op: Uuid,
        outcome: MaintenanceResult,
    ) -> Result<()> {
        ensure!(self.domain_id == domain, "wrong domain");
        self.write(|tx| {
            let (kind,thread,prior,start):(String,Uuid,Option<String>,Option<Uuid>)=tx.query_row(
                "SELECT o.kind,coalesce(o.thread_id,r.thread_id),o.result,e.start_id FROM operations o
                 LEFT JOIN runs r ON r.id=o.run_id LEFT JOIN turns e ON e.cancel_id=o.id
                 WHERE o.id=? AND o.delivery IS NOT NULL",[op],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
            let result=match (kind.as_str(),outcome) {
                ("cancel",MaintenanceResult::Cancelled(id,disposition)) if start==Some(id)=>serde_json::to_string(&disposition)?,
                ("close",MaintenanceResult::Closed)=>"closed".into(),
                ("ack",MaintenanceResult::Acknowledged)=>"acknowledged".into(),
                ("cancel"|"close"|"ack",MaintenanceResult::Rejected)=>"rejected".into(),
                _=>anyhow::bail!("wrong maintenance receipt"),
            };
            if let Some(prior)=prior {
                ensure!(prior==result,"conflicting maintenance receipt");
                return Ok(())
            }
            tx.execute("UPDATE operations SET result=? WHERE id=?",params![result,op])?;
            tx.execute("DELETE FROM rechecks WHERE operation_id=?",[op])?;
            if kind=="close" {
                if result=="closed" {
                    ensure!(tx.execute("UPDATE operations SET retired=1 WHERE id=(SELECT target_id FROM operations WHERE id=?)
                        AND kind='open' AND thread_id=? AND NOT retired",[op,thread])?==1,"stale Session close");
                    tx.execute("UPDATE threads SET target=NULL,session_id=NULL WHERE id=?",[thread])?;
                } else {
                    tx.execute("UPDATE threads SET open_error='session_close_rejected' WHERE id=?",[thread])?;
                }
            }
            if kind!="ack" {ack(tx,op)?;}
            advance(tx)?;
            Ok(())
        })
    }
}
