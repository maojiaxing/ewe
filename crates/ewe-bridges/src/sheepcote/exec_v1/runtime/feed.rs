//! Only subscribe RPCs borrow the grant. A live stream survives window renewal.
use super::*;
use crate::sheepcote::exec_v1::{Reason, control::Watch};
use ewe_core::turn_scheduler::{WatchScope, WorkerInventory};

pub(super) enum Update {
    Snapshot(WorkerInventory),
    Hint(Uuid),
}

pub(super) struct Feed {
    scope: WatchScope,
    enabled: bool,
    after: Option<u64>,
    stream: Option<Watch>,
    pub opening: JoinSet<Result<Watch, Reason>>,
    retry: Instant,
    failures: u32,
    pub inspect: HashSet<Uuid>,
    recovering: bool,
}

impl Feed {
    pub fn new(control: &Control, store: &TurnScheduler) -> Result<Self> {
        let scope = control
            .watch_scope()
            .map_err(|e| anyhow!("invalid watch scope: {e:?}"))?;
        let enabled = control
            .capabilities()
            .features
            .iter()
            .any(|f| f == "replay");
        let after = store.watch_cursor(&scope)?;
        let mut feed = Self {
            enabled,
            after,
            scope,
            stream: None,
            opening: JoinSet::new(),
            retry: Instant::now(),
            failures: 0,
            inspect: HashSet::new(),
            recovering: enabled,
        };
        if enabled && after.is_some() {
            feed.mark_active(store)?;
        }
        Ok(feed)
    }

    pub fn schedule(&mut self, control: &Arc<Control>, wake_at: &mut Instant) {
        if !self.enabled || self.stream.is_some() || !self.opening.is_empty() {
            return;
        }
        if self.retry > Instant::now() {
            *wake_at = (*wake_at).min(self.retry);
            return;
        }
        let control = control.clone();
        let after = self.after;
        let recovering = self.recovering;
        self.opening
            .spawn(async move { control.watch(after, recovering).await });
    }

    pub fn connecting(&self) -> bool {
        self.enabled && self.stream.is_none()
    }

    pub fn ready(&self) -> bool {
        self.stream.is_some()
    }

    fn mark_active(&mut self, store: &TurnScheduler) -> Result<()> {
        self.inspect.clear();
        for thread in store.pending_threads()? {
            if thread.spec.worker_store_id == self.scope.worker_store_id
                && let Some(start) = store.active_start(thread.thread_id)?
            {
                self.inspect.insert(start);
            }
        }
        Ok(())
    }

    // Cancellation safe: only wait for one frame or one RPC completion. Commit
    // outside select!, where another branch cannot discard a consumed event.
    pub async fn next(&mut self) -> Result<Option<Update>> {
        let result = if let Some(stream) = &mut self.stream {
            match stream.next(&self.scope).await {
                Ok(None) => return Ok(None),
                Ok(Some(start)) => {
                    self.failures = 0;
                    return Ok(Some(Update::Hint(start)));
                }
                Err(reason) => {
                    // A healthy idle subscription is not a run of failed retries.
                    if self.retry.elapsed() >= Duration::from_secs(10) {
                        self.failures = 0;
                    }
                    reason
                }
            }
        } else if let Some(opened) = self.opening.join_next().await {
            match opened? {
                Ok(mut stream) => {
                    self.retry = Instant::now();
                    self.recovering = false;
                    let snapshot = stream.snapshot.take();
                    self.stream = Some(stream);
                    return Ok(snapshot.map(Update::Snapshot));
                }
                Err(reason) => reason,
            }
        } else {
            return std::future::pending().await;
        };
        self.stream = None;
        match result {
            Reason::CursorGap => self.after = None,
            Reason::ExecutionUnknown | Reason::StorageUnavailable | Reason::Capacity => (),
            _ => anyhow::bail!("watch lost: {result:?}"),
        }
        ensure!(self.failures < 5, "watch retries exhausted: {result:?}");
        self.retry = Instant::now() + Duration::from_millis(100 << self.failures);
        self.failures += 1;
        Ok(None)
    }

    pub fn commit(&mut self, store: &mut TurnScheduler, update: Update) -> Result<()> {
        let cursor = self.stream.as_ref().expect("received stream").cursor;
        match update {
            Update::Hint(start) => store.record_watch(&self.scope, cursor, &[start])?,
            Update::Snapshot(mut inventory) => {
                if self.after.is_none() {
                    // Absence is not release. Recheck locally claimed Starts on a gap too.
                    self.mark_active(store)?;
                    inventory.operations.extend(&self.inspect);
                }
                store.record_worker_inventory(&self.scope, cursor, &inventory)?;
            }
        }
        self.after = Some(cursor);
        Ok(())
    }
}
