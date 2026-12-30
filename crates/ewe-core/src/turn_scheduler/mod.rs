//! Durable foreground Runs, Worker-verified Session bindings and reconciliation.
//! The caller authenticates the principal and checks current grants before entering
//! this boundary. No transport, polling or model work runs inside a transaction.

mod admission;
pub use admission::{
    MAX_ACTIVE_STARTS, MAX_PROMPT_BYTES, MAX_QUEUE_BYTES, MAX_QUEUE_ITEMS, MAX_ROOT_STARTS,
    MAX_SUBJECT_STARTS,
};
mod budget;
mod commands;
mod execution;
mod handoff;
pub use handoff::{Checkpoint, CheckpointStage};
mod maintenance;
pub use maintenance::{CancelDisposition, Maintenance, MaintenanceKind, MaintenanceResult};
mod output;
pub use output::{Output, OutputReader};
mod permissions;
pub use permissions::{
    Permission, PermissionDecision, PermissionKey, PermissionRequest, PermissionState, Reply,
    ReplyProbe, unix_ms,
};
mod recovery;
mod run_state;
mod sessions;
mod waits;
pub use recovery::{EmergencyCancel, Recheck, WatchScope, WorkerInventory};
pub use sessions::{PendingThread, SessionStep};
pub use waits::{DecisionAnswer, WaitSignal};
#[cfg(test)]
mod tests;

use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use std::{fs::OpenOptions, path::Path, time::Duration};
pub use uuid::Uuid;

pub fn new_id() -> Result<Uuid> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("scheduler identity: {e}"))?;
    Ok(uuid::Builder::from_random_bytes(bytes).into_uuid())
}

pub fn valid_id(id: Uuid) -> bool {
    id.get_version_num() == 4 && id.get_variant() == uuid::Variant::RFC4122
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionAccess {
    #[default]
    ReadOnly,
    Workspace,
}

/// Supplied by the host and matched against its live grant before dispatch.
/// Only names belong here; MCP commands, environment and credentials do not.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionPolicy {
    pub access: SessionAccess,
    pub mcp_names: Vec<String>,
    pub max_run_tokens: Option<i64>,
    pub max_run_ms: Option<i64>,
}

impl SessionPolicy {
    fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// Effective configuration, including a non-secret fingerprint of role, tools,
/// model and permissions. Never persist the credentials behind the fingerprint.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSpec {
    pub machine_id: String,
    pub worker_store_id: Uuid,
    pub profile_id: String,
    pub cwd: String,
    pub context_fingerprint: String,
    // Keep the byte representation of existing read-only targets and command digests.
    #[serde(default, skip_serializing_if = "SessionPolicy::is_default")]
    pub policy: SessionPolicy,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    pub spec: SessionSpec,
    pub session_id: Uuid,
    pub binding_generation: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Command {
    CreateThread {
        spec: SessionSpec,
    },
    Submit {
        thread_id: Uuid,
        prompt: String,
        after_stop: Option<Uuid>,
    },
    Continue {
        thread_id: Uuid,
        continues_from: Uuid,
        prompt: String,
    },
    Supplement {
        thread_id: Uuid,
        run_id: Uuid,
        expected_revision: i64,
        prompt: String,
    },
    Steer {
        thread_id: Uuid,
        run_id: Uuid,
        expected_revision: i64,
        prompt: String,
    },
    /// A policy may register one successor for the currently accepted Turn.
    PlanNextTurn {
        thread_id: Uuid,
        run_id: Uuid,
        after_turn_id: Uuid,
        prompt: String,
    },
    /// Verified by the host policy for this execution and workspace, not a UI draft.
    PlanHandoff {
        thread_id: Uuid,
        run_id: Uuid,
        after_turn_id: Uuid,
        epoch: u32,
        summary: String,
        markdown: String,
        workspace_version: String,
    },
    /// A policy-owned successor gated by a user decision or a specific host event.
    PlanWait {
        thread_id: Uuid,
        run_id: Uuid,
        after_turn_id: Uuid,
        prompt: String,
        question: String,
        signal: Option<WaitSignal>,
    },
    AnswerDecision {
        thread_id: Uuid,
        run_id: Uuid,
        after_turn_id: Uuid,
        expected_revision: i64,
        answer: DecisionAnswer,
    },
    Pause {
        thread_id: Uuid,
        run_id: Uuid,
        expected_revision: i64,
    },
    Resume {
        thread_id: Uuid,
        run_id: Uuid,
        expected_revision: i64,
    },
    Withdraw {
        thread_id: Uuid,
        run_id: Uuid,
        expected_revision: i64,
    },
    /// Explicitly waive one failed prerequisite, never an unconfirmed Stop.
    ConfirmQueued {
        thread_id: Uuid,
        run_id: Uuid,
        expected_revision: i64,
    },
    RetryOpen {
        thread_id: Uuid,
        expected_revision: i64,
    },
    ResumeQueue {
        thread_id: Uuid,
        expected_revision: i64,
    },
    Recheck {
        thread_id: Uuid,
        operation_id: Uuid,
        expected_revision: i64,
    },
    /// A human verified an unknown external effect. End the Run, never replay it.
    ReviewAndStop {
        thread_id: Uuid,
        run_id: Uuid,
        start_id: Uuid,
        expected_revision: i64,
        finding: Effects,
        evidence: String,
    },
    AnswerPermission {
        thread_id: Uuid,
        key: PermissionKey,
        decision: PermissionDecision,
    },
    Stop {
        thread_id: Uuid,
        run_id: Uuid,
    },
    StopAndReplace {
        thread_id: Uuid,
        run_id: Uuid,
        prompt: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Accepted,
    AlreadyDone,
    Conflict,
    Rejected,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    pub command_id: Uuid,
    pub disposition: Disposition,
    pub target_id: Uuid,
    pub revision: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control_revision: Option<i64>,
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Queued,
    Held,
    Running,
    Waiting,
    Pausing,
    Paused,
    Settling,
    Succeeded,
    Failed,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    Completed,
    Cancelled,
    Superseded,
    Failed,
    Interrupted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effects {
    None,
    Confirmed,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub context_tokens: Option<u64>,
    pub context_limit: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectReview {
    pub command_id: Uuid,
    pub subject: String,
    pub reviewed_at_ms: i64,
    pub finding: Effects,
    pub evidence: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Turn {
    pub prompt: String,
    pub start_id: Uuid,
    pub cancel_id: Option<Uuid>,
    pub turn_id: Option<Uuid>,
    pub stop_reason: Option<StopReason>,
    pub released: bool,
    pub effects: Option<Effects>,
    /// A settled Start without a Turn ID was definitively not started.
    pub settled: bool,
    pub superseded: bool,
    pub attempt: u32,
    pub resource_rejection: Option<Resource>,
    pub output: Option<Output>,
    pub usage: Option<TokenUsage>,
    pub effect_review: Option<EffectReview>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum RunWait {
    /// The matching permission records carry the request versions and deadlines.
    ToolPermission {
        start_id: Uuid,
    },
    Decision {
        start_id: Uuid,
    },
    External {
        start_id: Uuid,
        event_id: Uuid,
        deadline_ms: i64,
    },
    Resource {
        start_id: Uuid,
        reason: Resource,
        retry_ms: Option<i64>,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Supplement {
    pub command_id: Uuid,
    pub prompt: String,
    /// A claim, not an input acknowledgement. Delivery evidence belongs to the Turn.
    pub start_id: Option<Uuid>,
    pub returned: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    pub id: Uuid,
    pub continues_from: Option<Uuid>,
    pub supplements: Vec<Supplement>,
    pub prompt: String,
    pub state: RunState,
    pub control_revision: i64,
    pub waiting_for: Option<RunWait>,
    pub after_stop: Option<Uuid>,
    pub predecessor: Option<Uuid>,
    pub queue_block: Option<String>,
    pub stopping: bool,
    pub starts_remaining: usize,
    pub tokens_remaining: Option<i64>,
    pub deadline_ms: Option<i64>,
    pub budget_block: Option<String>,
    pub epoch: u32,
    pub checkpoints: Vec<Checkpoint>,
    pub turns: Vec<Turn>,
    pub next_after_turn_id: Option<Uuid>,
    pub next_prompt: Option<String>,
    pub decision_question: Option<String>,
    /// Latest claimed Turn projection, not proof that a Start is still active.
    pub start_id: Option<Uuid>,
    pub cancel_id: Option<Uuid>,
    pub turn_id: Option<Uuid>,
    pub stop_reason: Option<StopReason>,
    pub released: bool,
    pub effects: Option<Effects>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub domain_id: Uuid,
    pub revision: i64,
    pub thread_id: Uuid,
    pub queue_revision: i64,
    pub blocked_reason: Option<String>,
    pub recheck: Option<Recheck>,
    pub runs: Vec<Run>,
    pub permissions: Vec<Permission>,
}

/// Issued by the Worker, never regenerated to retry an operation.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Delivery {
    pub domain_id: Uuid,
    pub runtime_id: Uuid,
    pub control_generation: u64,
    pub window_id: Uuid,
}

pub enum Dispatch {
    Start {
        start_id: Uuid,
        prompt: String,
    },
    Cancel {
        operation_id: Uuid,
        target_start_id: Uuid,
        superseded: bool,
        timed_out: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resource {
    SessionBusy,
    WorkspaceBusy,
    Capacity,
}

/// Facts verified by the bridge against the operation receipt, not UI state.
pub enum Evidence {
    NotStarted,
    ResourceRejected {
        reason: Resource,
        retry_after_ms: Option<u64>,
    },
    Execution {
        turn_id: Uuid,
        stop_reason: Option<StopReason>,
        released: bool,
        effects: Effects,
        last_seq: u64,
        input_ack: Option<bool>,
        usage: Option<TokenUsage>,
    },
}

pub struct TurnScheduler {
    db: Connection,
    domain_id: Uuid,
    runtime_id: Uuid,
    control_generation: Option<u64>,
    active_limit: i64,
    frozen: bool,
    #[cfg(unix)]
    identity: (u64, u64),
}

#[cfg(unix)]
fn file_identity(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = path.symlink_metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

fn revision(db: &Connection) -> Result<i64> {
    Ok(
        db.query_row("SELECT revision FROM domain WHERE singleton=1", [], |r| {
            r.get(0)
        })?,
    )
}

fn queue_changed(tx: &Transaction<'_>, thread: Uuid) -> Result<()> {
    tx.execute(
        "UPDATE threads SET queue_revision=queue_revision+1,blocked_reason=NULL WHERE id=?",
        [thread],
    )?;
    Ok(())
}

fn advance(db: &Connection) -> Result<i64> {
    Ok(db.query_row(
        "UPDATE domain SET revision=revision+1 WHERE singleton=1 RETURNING revision",
        [],
        |r| r.get(0),
    )?)
}

impl TurnScheduler {
    /// Open the authoritative database in a private data directory. An existing
    /// empty, damaged or incompatible file is never treated as a fresh domain.
    pub fn open(path: &Path) -> Result<Self> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let fresh = match options.open(path) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
            Err(e) => return Err(e.into()),
        };
        #[cfg(unix)]
        let identity = file_identity(path)?;
        let mut db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(Duration::ZERO)?;
        // Exclusive WAL locking lasts for the connection, not just one command.
        db.execute_batch("PRAGMA locking_mode=EXCLUSIVE; PRAGMA foreign_keys=ON;")?;
        let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        ensure!(
            fresh || matches!(version, 2..=14),
            "unrecognized scheduler store"
        );
        #[cfg(unix)]
        let file_key = format!("{}:{}", identity.0, identity.1);
        #[cfg(unix)]
        if version >= 11 {
            let original: Option<String> = db.query_row(
                "SELECT store_identity FROM domain WHERE singleton=1",
                [],
                |r| r.get(0),
            )?;
            ensure!(
                original.as_ref() == Some(&file_key),
                "scheduler store copied or restored; manual reconciliation required"
            );
        }
        let mode: String = db.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))?;
        ensure!(mode == "wal", "scheduler requires WAL");
        db.pragma_update(None, "synchronous", "FULL")?;
        // SQLite requires FK enforcement off outside the transaction when rebuilding
        // a referenced table. Validate every reference before committing the rebuild.
        if version < 8 {
            db.pragma_update(None, "foreign_keys", false)?;
        }
        let tx = db.transaction()?;
        if fresh {
            tx.execute_batch(include_str!("schema.sql"))?;
            tx.execute("INSERT INTO domain(singleton,id) VALUES(1,?)", [new_id()?])?;
        }
        if version < 3 {
            tx.execute_batch(include_str!("recovery.sql"))?;
        }
        if version < 4 {
            tx.execute_batch(include_str!("permissions.sql"))?;
        }
        if version < 5 {
            tx.execute_batch(include_str!("turns.sql"))?;
        }
        if version < 6 {
            tx.execute_batch(include_str!("run_state.sql"))?;
        }
        if version < 7 {
            tx.execute_batch(
                "CREATE TABLE watch_cursors (
                    worker_store_id BLOB NOT NULL, owner TEXT NOT NULL, cursor TEXT NOT NULL,
                    PRIMARY KEY(worker_store_id,owner)
                );
                PRAGMA user_version = 7;",
            )?;
        }
        if version < 8 {
            tx.execute_batch(include_str!("output.sql"))?;
            tx.execute_batch(include_str!("maintenance.sql"))?;
        }
        if version < 9 {
            tx.execute_batch(include_str!("inputs.sql"))?;
            ensure!(
                !tx.prepare("PRAGMA foreign_key_check")?.exists([])?,
                "invalid scheduler references"
            );
        }
        if version < 10 {
            tx.execute_batch(
                "CREATE TABLE runtime_guard (
                    singleton INTEGER PRIMARY KEY CHECK (singleton=1),
                    worker_store_id BLOB NOT NULL, owner TEXT NOT NULL,
                    dirty INTEGER NOT NULL CHECK(dirty IN (0,1))
                );
                PRAGMA user_version = 10;",
            )?;
        }
        if version < 11 {
            tx.execute_batch(include_str!("admission.sql"))?;
            #[cfg(unix)]
            tx.execute("UPDATE domain SET store_identity=?", [file_key])?;
        }
        if version < 12 {
            tx.execute_batch(include_str!("budget.sql"))?;
        }
        // Early v12 development stores had budgets but no review columns.
        if version < 12
            || !tx
                .prepare("SELECT 1 FROM pragma_table_info('turns') WHERE name='effect_review'")?
                .exists([])?
        {
            tx.execute_batch(include_str!("review.sql"))?;
        }
        if version < 13 {
            tx.execute_batch(include_str!("queue.sql"))?;
            tx.execute_batch(include_str!("handoff.sql"))?;
        }
        if version < 14 {
            tx.execute_batch(include_str!("output_recovery.sql"))?;
        }
        // A new Runtime can query prior replies but cannot approve an old Start.
        if tx.execute(
            "UPDATE permissions SET state='revoked' WHERE state IN ('pending','answered')",
            [],
        )? != 0
        {
            advance(&tx)?;
        }
        let domain_id =
            tx.query_row("SELECT id FROM domain WHERE singleton=1", [], |r| r.get(0))?;
        ensure!(valid_id(domain_id), "invalid scheduler domain");
        tx.commit()?;
        db.pragma_update(None, "foreign_keys", true)?;
        Ok(Self {
            db,
            domain_id,
            runtime_id: new_id()?,
            control_generation: None,
            active_limit: MAX_ACTIVE_STARTS,
            frozen: false,
            #[cfg(unix)]
            identity,
        })
    }

    pub fn domain_id(&self) -> Uuid {
        self.domain_id
    }
    pub fn runtime_id(&self) -> Uuid {
        self.runtime_id
    }

    fn write<T>(&mut self, apply: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        ensure!(
            !self.frozen,
            "scheduler storage frozen; reconciliation required"
        );
        // A live WAL connection can still commit to an unlinked data directory.
        #[cfg(unix)]
        if self
            .db
            .path()
            .and_then(|p| file_identity(Path::new(p)).ok())
            != Some(self.identity)
        {
            self.frozen = true;
            anyhow::bail!("scheduler store removed or replaced");
        }
        let result: Result<T> = (|| {
            let tx = self.db.transaction()?;
            let value = apply(&tx)?;
            tx.commit()?;
            Ok(value)
        })();
        if let Err(e) = &result
            && e.is::<rusqlite::Error>()
        {
            self.frozen = true;
        }
        result
    }

    pub fn revision(&self) -> Result<i64> {
        revision(&self.db)
    }

    pub fn snapshot(&self, thread_id: Uuid) -> Result<Snapshot> {
        let (queue_revision, mut blocked_reason): (i64, Option<String>) = self
            .db
            .query_row(
                "SELECT queue_revision,coalesce(open_error,
                CASE WHEN EXISTS (SELECT 1 FROM turns e JOIN runs r ON e.run_id=r.id WHERE r.thread_id=threads.id
                    AND e.settled=0 AND e.released AND e.stop_reason IS NOT NULL AND e.effects=json_quote('unknown'))
                THEN 'effects_unknown' END,blocked_reason,
                CASE WHEN EXISTS (SELECT 1 FROM rechecks c JOIN operations o ON o.id=c.operation_id
                    WHERE c.thread_id=threads.id AND o.kind IN ('open','start','close') AND c.next_ms IS NULL)
                THEN 'recheck_required' END) FROM threads WHERE id=?",
                [thread_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or_else(|| anyhow::anyhow!("unknown thread"))?;
        if blocked_reason.is_none() {
            blocked_reason = admission::candidate(&self.db, thread_id, self.active_limit)?
                .and_then(|c| c.blocked)
                .map(str::to_owned);
        }
        let mut stmt = self.db.prepare(
            "SELECT id,prompt,json_quote(state),after_stop,predecessor,stopping,next_after_turn_id,next_prompt,
                    control_revision,waiting_start_id,(SELECT retry_ms FROM turns WHERE start_id=waiting_start_id),continues_from,
                    wait_question,wait_event_id,wait_deadline_ms,tokens_remaining,deadline_ms,budget_block,
                    (SELECT reason FROM queue_blocks WHERE run_id=runs.id),epoch
             FROM runs WHERE thread_id=? ORDER BY seq")?;
        let mut history = self.db.prepare(
            "SELECT prompt,start_id,cancel_id,turn_id,stop_reason,released,effects,settled,
                     cursor,final_seq,input_ack,truncated,next_ms IS NULL AND final_seq IS NOT cursor,
                     (SELECT group_concat(text,'' ORDER BY rowid) FROM output_chunks WHERE start_id=e.start_id),attempt,resource_rejection,superseded,usage,effect_review,recovery_seq
             FROM turns e LEFT JOIN turn_output USING(start_id) WHERE run_id=? ORDER BY seq",
        )?;
        let mut inputs = self.db.prepare(
            "SELECT command_id,prompt,start_id FROM supplements WHERE run_id=? ORDER BY seq",
        )?;
        let mut rows = stmt.query([thread_id])?;
        let mut runs = Vec::new();
        while let Some(row) = rows.next()? {
            let id: Uuid = row.get(0)?;
            let mut records = history.query([id])?;
            let mut turns = Vec::new();
            while let Some(record) = records.next()? {
                let reason: Option<String> = record.get(4)?;
                let effects: Option<String> = record.get(6)?;
                turns.push(Turn {
                    prompt: record.get(0)?,
                    start_id: record.get(1)?,
                    cancel_id: record.get(2)?,
                    turn_id: record.get(3)?,
                    stop_reason: reason.as_deref().map(serde_json::from_str).transpose()?,
                    released: record.get(5)?,
                    effects: effects.as_deref().map(serde_json::from_str).transpose()?,
                    settled: record.get(7)?,
                    superseded: record.get(16)?,
                    effect_review: record
                        .get::<_, Option<String>>(18)?
                        .as_deref()
                        .map(serde_json::from_str)
                        .transpose()?,
                    usage: record
                        .get::<_, Option<String>>(17)?
                        .as_deref()
                        .map(serde_json::from_str)
                        .transpose()?,
                    attempt: record.get(14)?,
                    resource_rejection: record
                        .get::<_, Option<String>>(15)?
                        .as_deref()
                        .map(serde_json::from_str)
                        .transpose()?,
                    output: match record.get(8)? {
                        Some(cursor) => Some(Output {
                            cursor,
                            final_seq: record.get(9)?,
                            recovery_seq: record.get(19)?,
                            input_ack: record.get(10)?,
                            truncated: record.get(11)?,
                            blocked: record.get(12)?,
                            text: record.get::<_, Option<String>>(13)?.unwrap_or_default(),
                        }),
                        None => None,
                    },
                });
            }
            let latest = turns.last();
            let state = serde_json::from_str(&row.get::<_, String>(2)?)?;
            let terminal = matches!(
                state,
                RunState::Stopped | RunState::Failed | RunState::Succeeded
            );
            let supplements = inputs
                .query_map([id], |r| {
                    let start_id: Option<Uuid> = r.get(2)?;
                    Ok(Supplement {
                        command_id: r.get(0)?,
                        prompt: r.get(1)?,
                        start_id,
                        returned: terminal && start_id.is_none(),
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            let decision_question: Option<String> = row.get(12)?;
            runs.push(Run {
                id,
                continues_from: row.get(11)?,
                supplements,
                prompt: row.get(1)?,
                state,
                after_stop: row.get(3)?,
                predecessor: row.get(4)?,
                queue_block: row.get(18)?,
                epoch: row.get(19)?,
                checkpoints: handoff::history(&self.db, id)?,
                stopping: row.get(5)?,
                next_after_turn_id: row.get(6)?,
                next_prompt: row.get(7)?,
                control_revision: row.get(8)?,
                waiting_for: match (
                    row.get::<_, Option<Uuid>>(9)?,
                    latest.and_then(|t| t.resource_rejection),
                ) {
                    (Some(start_id), Some(reason)) => Some(RunWait::Resource {
                        start_id,
                        reason,
                        retry_ms: row.get(10)?,
                    }),
                    (Some(start_id), None)
                        if decision_question.is_some() && latest.is_some_and(|t| t.settled) =>
                    {
                        Some(match row.get(13)? {
                            Some(event_id) => RunWait::External {
                                start_id,
                                event_id,
                                deadline_ms: row.get(14)?,
                            },
                            None => RunWait::Decision { start_id },
                        })
                    }
                    (Some(start_id), None) => Some(RunWait::ToolPermission { start_id }),
                    _ => None,
                },
                decision_question,
                start_id: latest.map(|t| t.start_id),
                cancel_id: latest.and_then(|t| t.cancel_id),
                turn_id: latest.and_then(|t| t.turn_id),
                stop_reason: latest.and_then(|t| t.stop_reason),
                released: latest.is_some_and(|t| t.released),
                effects: latest.and_then(|t| t.effects),
                starts_remaining: MAX_ROOT_STARTS.saturating_sub(turns.len()),
                tokens_remaining: row.get(15)?,
                deadline_ms: row.get(16)?,
                budget_block: row.get(17)?,
                turns,
            });
        }
        Ok(Snapshot {
            domain_id: self.domain_id,
            revision: revision(&self.db)?,
            thread_id,
            queue_revision,
            blocked_reason,
            recheck: self.recheck(thread_id)?,
            permissions: self.permissions(thread_id)?,
            runs,
        })
    }
}
