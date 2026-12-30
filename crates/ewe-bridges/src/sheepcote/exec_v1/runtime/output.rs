//! Output readers never own an execution or borrow its lease while waiting for frames.
use super::*;
use crate::sheepcote::exec_v1::{
    Reason,
    control::{ReadChannel, TIMEOUT, parse_generation},
};
use sheepcote_proto::methods::{AgentTurnStreamEvent, ExecOutputFrame};

type Attached = (
    Uuid,
    u64,
    bool,
    Result<(ReadChannel, u64, u64, bool), Reason>,
);

#[derive(Default)]
pub(super) struct Readers {
    active: HashSet<Uuid>,
    pub opening: JoinSet<Attached>,
    pub running: JoinSet<Result<Uuid>>,
}

impl Readers {
    pub fn schedule(
        &mut self,
        store: &TurnScheduler,
        control: &Arc<Control>,
        now: i64,
        wake: &mut Instant,
    ) -> Result<()> {
        for reader in store.pending_outputs()? {
            if self.opening.len() >= 8 {
                break;
            }
            let start = reader.start_id;
            if self.active.contains(&start) || !control.in_scope(&reader.spec) {
                continue;
            }
            if reader.next_ms > now {
                *wake = (*wake)
                    .min(Instant::now() + Duration::from_millis((reader.next_ms - now) as u64));
                continue;
            }
            self.active.insert(start);
            let control = control.clone();
            self.opening.spawn(async move {
                (
                    start,
                    reader.after,
                    reader.check_tail,
                    control.output_attach(start, reader.after).await,
                )
            });
        }
        Ok(())
    }

    pub fn closed(&mut self, start: Uuid) {
        self.active.remove(&start);
    }

    pub fn pump(&mut self, shared: Arc<Shared>, (start, mut after, check_tail, result): Attached) {
        self.running.spawn(async move {
            let (mut stream, mut cursor, last, mut truncated) = match result {
                Ok(header) => header,
                Err(Reason::CursorGap) => {
                    shared.store.lock().await.output_gap(start, after)?;
                    return Ok(start);
                }
                Err(_) => return Ok(start),
            };
            if check_tail {
                if last == after {
                    shared
                        .store
                        .lock()
                        .await
                        .check_output_tail(start, after, truncated)?;
                }
                return Ok(start);
            }
            loop {
                let mut text = String::new();
                let mut closed = false;
                let mut gap = false;
                let mut flush = None;
                for _ in 0..64 {
                    let frame = match flush {
                        None if !truncated => loop {
                            if let Ok(frame) = tokio::time::timeout(TIMEOUT, stream.next()).await {
                                break frame;
                            }
                            // Quiet live Turns are normal; promised replay or a final cursor is not.
                            if cursor < last || shared.store.lock().await.output_ended(start)? {
                                return Ok(start);
                            }
                        },
                        _ => match tokio::time::timeout_at(
                            *flush
                                .get_or_insert_with(|| Instant::now() + Duration::from_millis(40)),
                            stream.next(),
                        )
                        .await
                        {
                            Ok(result) => result,
                            Err(_) => break,
                        },
                    };
                    gap = matches!(frame, Err(Reason::CursorGap));
                    let Some((seq, delta)) = frame.ok().and_then(|f| decode(&f.payload)) else {
                        closed = true;
                        break;
                    };
                    if seq == 0 {
                        closed = true;
                        break;
                    }
                    if seq <= cursor {
                        continue;
                    }
                    if cursor.checked_add(1) != Some(seq) {
                        closed = true;
                        break;
                    }
                    cursor = seq;
                    if let Some(delta) = delta {
                        text.push_str(&delta);
                    }
                    flush.get_or_insert_with(|| Instant::now() + Duration::from_millis(40));
                }
                if cursor > after || truncated {
                    let mut store = shared.store.lock().await;
                    if !store.append_output(start, after, cursor, &text, truncated)? {
                        return Ok(start);
                    }
                    shared.publish(&store)?;
                    after = cursor;
                    truncated = false;
                } else {
                    // A full batch of duplicates must also spend the disconnect budget.
                    closed = true;
                }
                if gap {
                    shared.store.lock().await.output_gap(start, after)?;
                }
                if closed {
                    return Ok(start);
                }
            }
        });
    }
}

// v1 wraps the existing Turn envelope with a decimal-string counter. Keep only
// root assistant text, never tool arguments, subagent output or reasoning.
fn decode(bytes: &[u8]) -> Option<(u64, Option<String>)> {
    let event: ExecOutputFrame = serde_json::from_slice(bytes).ok()?;
    let seq = parse_generation(event.seq.as_str()).ok()?;
    let text = match event.event {
        AgentTurnStreamEvent::TextDelta { text }
            if event.scope_session_id.is_none() && event.scope_tool_call_id.is_none() =>
        {
            Some(text)
        }
        _ => None,
    };
    Some((seq, text))
}
