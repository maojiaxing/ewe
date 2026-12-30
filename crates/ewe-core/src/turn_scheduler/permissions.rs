use super::*;
use std::{
    collections::HashMap,
    time::{SystemTime, UNIX_EPOCH},
};

pub fn unix_ms() -> Result<i64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis()
        .try_into()?)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PermissionKey {
    pub run_id: Uuid,
    pub start_id: Uuid,
    pub turn_id: Uuid,
    pub control_generation: u64,
    pub permission_id: Uuid,
    pub permission_revision: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
    Allow,
    Deny,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionState {
    Pending,
    Answered,
    Unconfirmed,
    Allowed,
    Denied,
    Rejected,
    Revoked,
    Expired,
}

// Never log tool summaries or the authenticated principal behind an answer.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Permission {
    pub key: PermissionKey,
    pub expires_at_ms: i64,
    pub tool_summary: String,
    pub state: PermissionState,
    pub decision: Option<PermissionDecision>,
    pub operation_id: Option<Uuid>,
    pub recheck: Option<Recheck>,
}

#[derive(PartialEq, Eq)]
pub struct PermissionRequest {
    pub id: Uuid,
    pub revision: String,
    pub expires_at_ms: i64,
    pub tool_summary: String,
}

pub struct Reply {
    pub operation_id: Uuid,
    pub key: PermissionKey,
    pub decision: PermissionDecision,
    pub expires_at_ms: i64,
}

pub struct ReplyProbe {
    pub thread_id: Uuid,
    pub spec: SessionSpec,
    pub operation_id: Uuid,
    pub recheck: Option<Recheck>,
}

pub(super) fn revoke(tx: &Transaction<'_>, start: Uuid) -> Result<()> {
    tx.execute(
        "UPDATE permissions SET state='revoked' WHERE state IN ('pending','answered')
        AND start_id=?",
        [start],
    )?;
    Ok(())
}

pub(super) fn answer(
    tx: &Transaction<'_>,
    thread: Uuid,
    subject: &str,
    key: &PermissionKey,
    decision: PermissionDecision,
) -> Result<commands::Decision> {
    let id = key.permission_id;
    let delivery = tx.query_row(
        "SELECT s.delivery FROM permissions p JOIN operations s ON s.id=p.start_id
         JOIN turns e ON e.start_id=p.start_id JOIN runs r ON r.id=e.run_id
         WHERE r.thread_id=? AND r.id=? AND e.turn_id=? AND NOT r.stopping
         AND (r.state='waiting' OR (r.state='pausing' AND ?))
         AND (?4 OR r.deadline_ms IS NULL OR r.deadline_ms>?8)
         AND e.settled=0 AND e.stop_reason IS NULL AND NOT e.released
         AND s.id=?5 AND p.permission_id=?6 AND p.revision=?7 AND p.state='pending' AND p.expires_at_ms>?8",
        params![thread,key.run_id,key.turn_id,decision==PermissionDecision::Deny,key.start_id,id,key.permission_revision,unix_ms()?], |r| r.get::<_,String>(0)
    ).optional()?;
    let grant = delivery
        .as_deref()
        .map(serde_json::from_str::<Delivery>)
        .transpose()?;
    if grant.is_none_or(|g| g.control_generation != key.control_generation) {
        return Ok((id, Disposition::Conflict, Some("permission_stale")));
    }
    let op = new_id()?;
    tx.execute(
        "INSERT INTO operations(id,run_id,kind) VALUES(?,?,'permission')",
        [op, key.run_id],
    )?;
    tx.execute("UPDATE permissions SET state='answered',subject=?,decision=json_extract(?,'$'),operation_id=?
        WHERE start_id=? AND permission_id=? AND revision=?",
        params![subject,serde_json::to_string(&decision)?,op,key.start_id,id,key.permission_revision])?;
    // Explicit input starts a new observation cycle. Inspect again before delivery.
    tx.execute("DELETE FROM rechecks WHERE operation_id=?", [key.start_id])?;
    Ok((id, Disposition::Accepted, None))
}

impl TurnScheduler {
    pub(super) fn permissions(&self, thread: Uuid) -> Result<Vec<Permission>> {
        let mut stmt = self.db.prepare(
            "SELECT r.id,s.id,e.turn_id,s.delivery,p.permission_id,p.revision,p.expires_at_ms,p.tool_summary,
                    json_quote(p.state),json_quote(p.decision),p.operation_id
             FROM permissions p JOIN operations s ON s.id=p.start_id
             JOIN turns e ON e.start_id=p.start_id JOIN runs r ON r.id=e.run_id
             WHERE r.thread_id=? ORDER BY p.rowid")?;
        let mut rows = stmt.query([thread])?;
        let mut permissions = Vec::new();
        while let Some(row) = rows.next()? {
            let delivery: Delivery = serde_json::from_str(&row.get::<_, String>(3)?)?;
            let operation_id = row.get(10)?;
            let state = serde_json::from_str(&row.get::<_, String>(8)?)?;
            permissions.push(Permission {
                key: PermissionKey {
                    run_id: row.get(0)?,
                    start_id: row.get(1)?,
                    turn_id: row.get(2)?,
                    control_generation: delivery.control_generation,
                    permission_id: row.get(4)?,
                    permission_revision: row.get(5)?,
                },
                expires_at_ms: row.get(6)?,
                tool_summary: row.get(7)?,
                state,
                decision: serde_json::from_str(&row.get::<_, String>(9)?)?,
                operation_id,
                recheck: if state == PermissionState::Unconfirmed {
                    self.operation_check(thread, operation_id)?
                } else {
                    None
                },
            });
        }
        Ok(permissions)
    }

    /// A complete, correlated Worker snapshot, never a client-supplied card.
    pub fn sync_permissions(
        &mut self,
        delivery: Delivery,
        start: Uuid,
        turn: Uuid,
        pending: &[PermissionRequest],
    ) -> Result<()> {
        self.check_delivery(delivery)?;
        let mut by_id = HashMap::new();
        ensure!(
            pending.iter().all(|p| valid_id(p.id)
                && by_id.insert(p.id, p).is_none()
                && !p.revision.is_empty()
                && p.revision.bytes().all(|b| b.is_ascii_digit())
                && !p.tool_summary.trim().is_empty()),
            "invalid permission snapshot"
        );
        self.write(|tx| {
            let original = tx.query_row(
                "SELECT s.delivery,r.id FROM operations s JOIN turns e ON e.start_id=s.id JOIN runs r ON r.id=e.run_id
                 WHERE s.id=? AND e.turn_id=? AND r.state IN ('running','waiting','pausing') AND NOT r.stopping
                 AND e.settled=0 AND e.cancel_id IS NULL AND e.stop_reason IS NULL AND NOT e.released", [start,turn],
                |r| Ok((r.get::<_,String>(0)?,r.get::<_,Uuid>(1)?))).optional()?;
            let Some((original,run)) = original else { return Ok(()) };
            let grant: Delivery = serde_json::from_str(&original)?;
            let mut changed = run_state::permission_wait(tx,run,(!pending.is_empty()).then_some(start))?;
            if grant.runtime_id != delivery.runtime_id || grant.control_generation != delivery.control_generation {
                // A new controller can observe the wait, never answer an old Start.
                if changed != 0 { advance(tx)?; }
                return Ok(());
            }
            let now = unix_ms()?;
            let mut stmt = tx.prepare("SELECT permission_id,revision,expires_at_ms,tool_summary FROM permissions
                WHERE start_id=? AND state IN ('pending','answered')")?;
            let current = stmt.query_map([start], |r| Ok(PermissionRequest {
                id:r.get(0)?, revision:r.get(1)?, expires_at_ms:r.get(2)?, tool_summary:r.get(3)?,
            }))?.collect::<rusqlite::Result<Vec<_>>>()?;
            for old in current {
                if by_id.get(&old.id).copied() != Some(&old) {
                    changed += tx.execute("UPDATE permissions SET state='revoked' WHERE start_id=? AND permission_id=? AND revision=?",
                        params![start,old.id,old.revision])?;
                }
            }
            for p in pending.iter().filter(|p| p.expires_at_ms>now) {
                // Never reopen an answered, revoked or expired version, even on a stale snapshot.
                changed += tx.execute("INSERT INTO permissions(start_id,permission_id,revision,expires_at_ms,tool_summary,state)
                    VALUES(?,?,?,?,?,'pending') ON CONFLICT(start_id,permission_id,revision) DO NOTHING",
                    params![start,p.id,p.revision,p.expires_at_ms,p.tool_summary])?;
            }
            if changed != 0 { advance(tx)?; }
            Ok(())
        })
    }

    pub fn expire_permissions(&mut self, now: i64) -> Result<Option<i64>> {
        self.write(|tx| {
            if tx.execute("UPDATE permissions SET state='expired' WHERE state IN ('pending','answered') AND expires_at_ms<=?", [now])? != 0 {
                advance(tx)?;
            }
            Ok(tx.query_row("SELECT min(expires_at_ms) FROM permissions WHERE state IN ('pending','answered')", [], |r| r.get(0))?)
        })
    }

    pub fn awaiting_answer(&self, start: Uuid) -> Result<Option<Uuid>> {
        Ok(self.db.query_row("SELECT operation_id FROM permissions WHERE start_id=? AND state='answered' ORDER BY rowid LIMIT 1",
            [start], |r| r.get(0)).optional()?)
    }

    /// Called only after a fresh inspection. The resolver checks local grants, never performs I/O.
    pub fn claim_permission(
        &mut self,
        delivery: Delivery,
        operation: Uuid,
        authorized: impl FnOnce(Uuid, &str, &SessionSpec) -> bool,
    ) -> Result<Option<Reply>> {
        self.check_delivery(delivery)?;
        self.write(|tx| {
            let mut stmt = tx.prepare(
                "SELECT t.id,t.spec,p.subject,r.id,s.id,e.turn_id,s.delivery,p.permission_id,p.revision,
                        json_quote(p.decision),p.expires_at_ms,r.deadline_ms
                 FROM permissions p JOIN operations s ON s.id=p.start_id JOIN turns e ON e.start_id=p.start_id
                 JOIN runs r ON r.id=e.run_id JOIN threads t ON t.id=r.thread_id
                 WHERE p.operation_id=? AND p.state='answered' AND NOT r.stopping
                 AND (r.state='waiting' OR (r.state='pausing' AND p.decision='deny'))
                 AND e.settled=0 AND e.stop_reason IS NULL AND NOT e.released"
            )?;
            let mut rows = stmt.query([operation])?;
            let Some(row) = rows.next()? else { return Ok(None) };
            let grant: Delivery = serde_json::from_str(&row.get::<_, String>(6)?)?;
            let mut reply = Reply {
                operation_id: operation,
                key: PermissionKey {
                    run_id: row.get(3)?,
                    start_id: row.get(4)?,
                    turn_id: row.get(5)?,
                    control_generation: grant.control_generation,
                    permission_id: row.get(7)?,
                    permission_revision: row.get(8)?,
                },
                decision: serde_json::from_str(&row.get::<_, String>(9)?)?,
                expires_at_ms: row.get(10)?,
            };
            if reply.decision == PermissionDecision::Allow && let Some(deadline) = row.get::<_,Option<i64>>(11)? {
                reply.expires_at_ms = reply.expires_at_ms.min(deadline);
            }
            let valid = grant.runtime_id == delivery.runtime_id
                && grant.control_generation == delivery.control_generation
                && authorized(row.get(0)?, &row.get::<_, String>(2)?, &serde_json::from_str(&row.get::<_, String>(1)?)?);
            drop(rows);
            let state = if reply.expires_at_ms <= unix_ms()? {
                "expired"
            } else if valid {
                "unconfirmed"
            } else {
                "revoked"
            };
            tx.execute("UPDATE permissions SET state=? WHERE operation_id=?", params![state,operation])?;
            // Multiple windows may have answered different tools before this inspection.
            tx.execute("UPDATE rechecks SET next_ms=0 WHERE operation_id=?1 AND next_ms>0
                AND EXISTS (SELECT 1 FROM permissions WHERE start_id=?1 AND state='answered')", [reply.key.start_id])?;
            advance(tx)?;
            if state != "unconfirmed" { return Ok(None); }
            let claimed = tx.execute(
                "UPDATE operations SET delivery=? WHERE id=? AND kind='permission' AND delivery IS NULL",
                params![serde_json::to_string(&delivery)?, operation],
            )?;
            ensure!(claimed == 1, "reply already claimed");
            Ok(Some(reply))
        })
    }

    /// Independent of foreground Start probes: even a finished Run may owe a receipt.
    pub fn reply_probes(&self) -> Result<Vec<ReplyProbe>> {
        let mut stmt = self.db.prepare("SELECT t.id,t.spec,p.operation_id FROM permissions p JOIN operations o ON o.id=p.operation_id
            JOIN runs r ON r.id=o.run_id JOIN threads t ON t.id=r.thread_id WHERE p.state='unconfirmed' ORDER BY p.rowid")?;
        let mut rows = stmt.query([])?;
        let mut probes = Vec::new();
        while let Some(row) = rows.next()? {
            let thread_id = row.get(0)?;
            let operation_id = row.get(2)?;
            probes.push(ReplyProbe {
                thread_id,
                operation_id,
                spec: serde_json::from_str(&row.get::<_, String>(1)?)?,
                recheck: self.operation_check(thread_id, Some(operation_id))?,
            });
        }
        Ok(probes)
    }

    /// None is an explicit not-started rejection, never a transport failure.
    pub fn record_reply(
        &mut self,
        domain: Uuid,
        operation: Uuid,
        outcome: Option<(Uuid, PermissionDecision)>,
    ) -> Result<()> {
        ensure!(self.domain_id == domain, "wrong domain");
        self.write(|tx| {
            let (id, decision, prior): (Uuid, String, String) = tx.query_row(
                "SELECT permission_id,json_quote(decision),state FROM permissions WHERE operation_id=?",
                [operation], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
            ).optional()?.ok_or_else(|| anyhow::anyhow!("unknown reply"))?;
            let state = match outcome {
                Some((permission, answer)) => {
                    ensure!(permission == id && answer == serde_json::from_str::<PermissionDecision>(&decision)?,
                        "permission receipt mismatch");
                    match answer {
                        PermissionDecision::Allow => "allowed",
                        PermissionDecision::Deny => "denied",
                    }
                }
                None => "rejected",
            };
            if prior == state { return Ok(()); }
            ensure!(prior == "unconfirmed", "unexpected permission receipt");
            tx.execute("UPDATE permissions SET state=? WHERE operation_id=?", params![state,operation])?;
            tx.execute("DELETE FROM rechecks WHERE operation_id=?", [operation])?;
            maintenance::ack(tx,operation)?;
            advance(tx)?;
            Ok(())
        })
    }
}
