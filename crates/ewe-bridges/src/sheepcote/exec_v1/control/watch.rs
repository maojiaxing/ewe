//! The watch belongs to the connection that acquired control, not the current bridge route.
use super::*;
use ewe_core::turn_scheduler::{EmergencyCancel, WatchScope, WorkerInventory};
use sheepcote_proto::{
    frame::{Frame, FrameKind},
    methods::{
        ExecControlEvent, ExecControlPayload, ExecGetOperationResult, ExecListUnsettledResult,
        ExecWatchResult,
    },
};
use std::collections::HashSet;
use tokio::sync::mpsc;

pub(in crate::sheepcote::exec_v1) struct Watch {
    stream: ReadChannel,
    pub cursor: u64,
    pub snapshot: Option<WorkerInventory>,
}

pub(in crate::sheepcote::exec_v1) struct ReadChannel {
    session: SessionHandle,
    channel: u32,
    frames: Option<mpsc::Receiver<Frame>>,
}

impl Drop for ReadChannel {
    fn drop(&mut self) {
        // This channel is read-only: no outbound data needs draining. A Close
        // in the transport's control queue does not retire the scheduler slot.
        self.session.scheduler().remove_channel(self.channel);
        if let Some(mut frames) = self.frames.take()
            && !self.session.is_closed()
        {
            let session = self.session.clone();
            let channel = self.channel;
            session.send_close(channel, None);
            // Keep the sink bound until the Worker's Close, not in the early buffer.
            tokio::spawn(async move {
                let _ = tokio::time::timeout(TIMEOUT, async {
                    while let Some(frame) = frames.recv().await {
                        if frame.kind == FrameKind::Close {
                            break;
                        }
                    }
                })
                .await;
                session.unregister_channel(channel);
            });
        } else {
            self.session.unregister_channel(self.channel);
        }
    }
}

impl Control {
    pub(in crate::sheepcote::exec_v1) fn watch_scope(&self) -> Result<WatchScope, Reason> {
        Ok(WatchScope {
            domain_id: self.delivery.domain_id,
            worker_store_id: self
                .scope
                .worker_store_id
                .parse()
                .map_err(|_| Reason::StoreMismatch)?,
            owner: self
                .session
                .principal()
                .owner_user_id
                .clone()
                .ok_or(Reason::AccessDenied)?,
        })
    }

    async fn list_unsettled(&self) -> Result<(u64, WorkerInventory), Reason> {
        let mut cursor = None;
        let mut inventory = WorkerInventory::default();
        let mut tokens = HashSet::new();
        let mut params = json!({});
        loop {
            let page: ExecListUnsettledResult =
                self.query("agent.exec.list_unsettled", params).await?;
            let at = parse_generation(page.snapshot_cursor.as_str())?;
            if cursor.replace(at).is_some_and(|old| old != at) {
                return Err(Reason::CursorGap);
            }
            for item in page.items {
                use ExecGetOperationResult::*;
                use sheepcote_proto::methods::ExecCommittedValue;
                let emergency = match &item {
                    Committed {
                        operation_id,
                        value: ExecCommittedValue::Cancel(v),
                    } if v.reason == Some(CancelReason::Emergency) => {
                        if operation_id == &v.target_start_id {
                            return Err(Reason::ExecutionUnknown);
                        }
                        use sheepcote_proto::methods::ExecCancelDisposition as Wire;
                        inventory.emergency_cancels.push(EmergencyCancel {
                            operation_id: operation_id
                                .as_str()
                                .parse()
                                .map_err(|_| Reason::ExecutionUnknown)?,
                            target_start_id: v
                                .target_start_id
                                .as_str()
                                .parse()
                                .map_err(|_| Reason::ExecutionUnknown)?,
                            disposition: match v.disposition {
                                Wire::AlreadyFinished => Disposition::AlreadyFinished,
                                Wire::Prevented => Disposition::Prevented,
                                Wire::Requested => Disposition::Requested,
                            },
                        });
                        continue;
                    }
                    Prevented {
                        operation_id,
                        value,
                    } if value.reason == Some(CancelReason::Emergency) => {
                        if *operation_id != value.start_id {
                            return Err(Reason::ExecutionUnknown);
                        }
                        Some(operation_id)
                    }
                    Accepted {
                        operation_id,
                        execution: Some(e),
                        value,
                    } if e.cancel_reason == Some(CancelReason::Emergency) => {
                        if *operation_id != value.start_id
                            || e.start_id != *operation_id
                            || value.turn_id != e.turn_id
                            || value.binding != e.binding
                            || !e.cancel_requested
                        {
                            return Err(Reason::ExecutionUnknown);
                        }
                        Some(operation_id)
                    }
                    _ => None,
                };
                if let Some(id) = emergency {
                    inventory
                        .emergency_starts
                        .push(id.as_str().parse().map_err(|_| Reason::ExecutionUnknown)?);
                }
                let (Accepted { operation_id, .. }
                | Committed { operation_id, .. }
                | Rejected { operation_id, .. }
                | Prevented { operation_id, .. }) = item;
                inventory.operations.push(
                    operation_id
                        .as_str()
                        .parse()
                        .map_err(|_| Reason::ExecutionUnknown)?,
                );
            }
            let Some(token) = page.next_page_token else {
                return Ok((at, inventory));
            };
            if token.is_empty() || !tokens.insert(token.clone()) {
                return Err(Reason::CursorGap);
            }
            params = json!({"page_token":token});
        }
    }

    pub(in crate::sheepcote::exec_v1) async fn watch(
        &self,
        after: Option<u64>,
        recovering: bool,
    ) -> Result<Watch, Reason> {
        // An emergency Cancel can commit after the Turn finished, with no new Watch event.
        let (cursor, snapshot) = match after {
            Some(cursor) if !recovering => (cursor, None),
            _ => {
                let (at, inventory) = tokio::time::timeout(TIMEOUT, self.list_unsettled())
                    .await
                    .map_err(|_| Reason::ExecutionUnknown)??;
                // Preserve the committed cursor on restart. A fresh inventory must not skip replay.
                match after {
                    Some(saved) if at < saved => return Err(Reason::StoreMismatch),
                    Some(saved) => (saved, Some(inventory)),
                    None => (at, Some(inventory)),
                }
            }
        };
        let opened = self
            .query(
                "agent.exec.watch",
                json!({"after_cursor":cursor.to_string()}),
            )
            .await;
        let channel = match opened {
            Ok(ExecWatchResult { channel }) if channel != 0 && channel % 2 == 0 => channel,
            Err(reason) if reason != Reason::ExecutionUnknown => return Err(reason),
            // A lost reply may leave a live remote stream with no channel ID to
            // close. Do not multiply it or keep its lease alive by renewing.
            _ => {
                self.lost.store(true, Ordering::Release);
                return Err(Reason::ExecutionUnknown);
            }
        };
        Ok(Watch {
            stream: self.reader(channel),
            cursor,
            snapshot,
        })
    }
}

impl Control {
    fn reader(&self, channel: u32) -> ReadChannel {
        ReadChannel {
            session: self.session.clone(),
            channel,
            frames: Some(self.session.register_channel(channel, 64)),
        }
    }

    pub(in crate::sheepcote::exec_v1) async fn output_attach(
        &self,
        start: Uuid,
        after: u64,
    ) -> Result<(ReadChannel, u64, u64, bool), Reason> {
        let header: sheepcote_proto::methods::ExecOutputAttachResult = self
            .query(
                "agent.exec.output_attach",
                json!({"start_id":start,"after_seq":after.to_string()}),
            )
            .await?;
        if header.channel == 0 || header.channel % 2 != 0 {
            return Err(Reason::ExecutionUnknown);
        }
        let stream = self.reader(header.channel);
        let first = parse_generation(header.earliest_seq.as_str())?;
        let last = parse_generation(header.last_seq.as_str())?;
        let before = first.checked_sub(1).ok_or(Reason::CursorGap)?;
        if last < after || before > last || (before > after && !header.truncated) {
            return Err(Reason::CursorGap);
        }
        Ok((stream, after.max(before), last, header.truncated))
    }
}

impl ReadChannel {
    pub(in crate::sheepcote::exec_v1) async fn next(&mut self) -> Result<Frame, Reason> {
        let frame = self
            .frames
            .as_mut()
            .ok_or(Reason::StaleControl)?
            .recv()
            .await
            .ok_or(Reason::StaleControl)?;
        match frame.kind {
            FrameKind::Close => {
                self.frames = None;
                let reason = frame.parse_close().ok().flatten().and_then(|p| p.reason);
                return Err(match reason.as_deref() {
                    Some("cursor_gap") => Reason::CursorGap,
                    Some("stale_control") => Reason::StaleControl,
                    Some("access_denied") => Reason::AccessDenied,
                    _ => Reason::ExecutionUnknown,
                });
            }
            FrameKind::Data => self
                .session
                .send_credit(self.channel, frame.payload.len() as u32),
            _ => return Err(Reason::CursorGap),
        }
        Ok(frame)
    }
}

impl Watch {
    pub async fn next(&mut self, scope: &WatchScope) -> Result<Option<Uuid>, Reason> {
        let frame = self.stream.next().await?;
        let event: ExecControlEvent =
            serde_json::from_slice(&frame.payload).map_err(|_| Reason::CursorGap)?;
        if event.worker_store_id.as_str() != scope.worker_store_id.to_string()
            || event.domain_id.as_str() != scope.domain_id.to_string()
        {
            return Err(Reason::StoreMismatch);
        }
        let cursor = parse_generation(event.cursor.as_str())?;
        if cursor <= self.cursor {
            return Ok(None);
        }
        if cursor != self.cursor + 1 {
            return Err(Reason::CursorGap);
        }
        let start = match event.event {
            ExecControlPayload::PermissionChanged(p) => p.start_id,
            ExecControlPayload::ExecutionChanged(e)
            | ExecControlPayload::TurnFinished(e)
            | ExecControlPayload::ExecutionReleased(e) => e.start_id,
        };
        self.cursor = cursor;
        Ok(Some(
            start
                .as_str()
                .parse()
                .map_err(|_| Reason::ExecutionUnknown)?,
        ))
    }
}
