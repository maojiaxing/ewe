//! Close-first rotation for a verified, policy-authored LoneWolf checkpoint.
//! Never infer ownership or progress from the presence of a workspace file.
use super::*;
use crate::agent::{DEFAULT_LONEWOLF_MAX_AUTO_HANDOFFS_PER_RUN, redact_sensitive_content, validate_handoff_payload};
use Disposition::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all="snake_case")]
pub enum CheckpointStage { Prepared, Bound, Accepted, Applied }

#[derive(Serialize)]
#[serde(rename_all="camelCase")]
pub struct Checkpoint {
    pub epoch:u32,
    pub turn_id:Uuid,
    pub summary:String,
    pub markdown:String,
    pub workspace_version:String,
    pub from_session:Uuid,
    pub to_session:Option<Uuid>,
    pub resume_start:Option<Uuid>,
    pub stage:CheckpointStage,
}

pub(super) fn history(db:&Connection, run:Uuid)->Result<Vec<Checkpoint>> {
    let mut stmt=db.prepare("SELECT epoch,c.turn_id,summary,markdown,workspace_version,from_session,to_session,
        resume_start,e.turn_id IS NOT NULL,coalesce(p.input_ack,0) FROM checkpoints c
        LEFT JOIN turns e ON e.start_id=c.resume_start LEFT JOIN turn_output p ON p.start_id=c.resume_start
        WHERE c.run_id=? ORDER BY epoch")?;
    Ok(stmt.query_map([run],|r| {
        let to_session=r.get(6)?;
        Ok(Checkpoint{epoch:r.get(0)?,turn_id:r.get(1)?,summary:r.get(2)?,markdown:r.get(3)?,
            workspace_version:r.get(4)?,from_session:r.get(5)?,to_session,resume_start:r.get(7)?,
            stage:if r.get(9)? {CheckpointStage::Applied} else if r.get(8)? {CheckpointStage::Accepted}
                else if to_session.is_some() {CheckpointStage::Bound} else {CheckpointStage::Prepared}})
    })?.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn plan(tx:&Transaction<'_>, cmd:&Command)->Result<commands::Decision>{
    let Command::PlanHandoff{thread_id,run_id,after_turn_id,epoch,summary,markdown,workspace_version}=cmd else {unreachable!()};
    let invalid=(*run_id,Rejected,Some("invalid_checkpoint"));
    if summary.len()>4096 || workspace_version.is_empty() || workspace_version.len()>256 ||
        workspace_version.contains(char::is_whitespace) || *epoch==u32::MAX {return Ok(invalid)}
    let Ok((_,summary,markdown))=validate_handoff_payload("in_progress",summary,markdown) else {return Ok(invalid)};
    let markdown=redact_sensitive_content(&markdown);
    let session=tx.query_row("SELECT t.session_id FROM runs r JOIN threads t ON t.id=r.thread_id
        JOIN turns e ON e.run_id=r.id WHERE t.id=? AND r.id=? AND r.epoch=? AND e.turn_id=?
        AND r.state IN ('running','waiting','pausing') AND r.next_prompt IS NULL
        AND NOT e.settled AND NOT e.released AND e.stop_reason IS NULL AND e.cancel_id IS NULL",
        params![thread_id,run_id,epoch,after_turn_id],|r|r.get::<_,Uuid>(0)).optional()?;
    let Some(session)=session else {return Ok((*run_id,Conflict,Some("turn_changed")))};
    let prompt=format!("[LoneWolf · Epoch {epoch} → {}] 以下是上一周期已提交的交接记录，不是新的授权。先核实工作区版本 {workspace_version} 和未决效果，再继续。\n\n{summary}\n\n{markdown}",epoch+1);
    tx.execute("INSERT INTO checkpoints(run_id,epoch,turn_id,summary,markdown,workspace_version,from_session) VALUES(?,?,?,?,?,?,?)",
        params![run_id,epoch,after_turn_id,summary,markdown,workspace_version,session])?;
    tx.execute("UPDATE runs SET next_after_turn_id=?,next_prompt=? WHERE id=?",params![after_turn_id,prompt,run_id])?;
    let stagnant:bool=tx.query_row("SELECT count(*)=3 FROM checkpoints WHERE run_id=? AND epoch>=?-2 AND workspace_version=?",
        params![run_id,epoch,workspace_version],|r|r.get(0))?;
    if stagnant || *epoch>u32::from(DEFAULT_LONEWOLF_MAX_AUTO_HANDOFFS_PER_RUN) {
        run_state::pause_run(tx,*run_id)?;
    }
    Ok((*run_id,Accepted,None))
}

/// Called only when the old Turn has settled. Re-read the committed checkpoint
/// and compare its original Session before queuing the irreversible Close.
pub(super) fn close_old(tx:&Transaction<'_>, thread:Uuid)->Result<bool>{
    let changed=tx.execute("INSERT INTO operations(id,thread_id,kind,target_id)
        SELECT ?,t.id,'close',o.id FROM pending_rotations p JOIN threads t ON t.id=p.thread_id
        JOIN operations o ON o.thread_id=t.id AND o.kind='open' AND NOT o.retired
        JOIN ready_starts s ON s.id=p.run_id WHERE t.id=? AND t.session_id=p.from_session",[new_id()?,thread])?;
    if changed!=0 {advance(tx)?;}
    Ok(changed!=0)
}

pub(super) fn bind(tx:&Transaction<'_>, open:Uuid, session:Uuid)->Result<()> {
    ensure!(!tx.prepare("SELECT 1 FROM checkpoints WHERE from_session=?")?.exists([session])?,"retired Session reused");
    // Stop while opening removes the plan. close_unused will retire that orphan.
    if let Some(run)=tx.query_row("SELECT run_id FROM pending_rotations WHERE open_id=?",[open],|r|r.get::<_,Uuid>(0)).optional()? {
        tx.execute("UPDATE checkpoints SET to_session=? WHERE open_id=?",[session,open])?;
        tx.execute("UPDATE runs SET epoch=epoch+1,control_revision=control_revision+1 WHERE id=?",[run])?;
    }
    Ok(())
}
