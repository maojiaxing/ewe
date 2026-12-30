//! A control grant is tied to one authenticated connection. It is never
//! reconstructed from a database, nor transferred on a transport reconnect.

#[cfg(test)]
mod tests;
mod watch;
pub(super) use watch::{ReadChannel, Watch};

use super::*;
use ewe_core::turn_scheduler::{Delivery, Uuid, new_id};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sheepcote_runtime::SessionHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::time::Instant;

pub(super) const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Deserialize)]
struct Grant {
    control_generation: Option<String>,
    lease_ms: u64,
    window_id: String,
    window_ms: u64,
}

#[derive(Deserialize)]
struct Released {
    released: bool,
}

struct Deadlines {
    renew: Instant,
    lease: Instant,
    window: Instant,
}

impl Grant {
    fn deadlines(&self, sent: Instant) -> Result<Deadlines, Reason> {
        if !valid_id(&self.window_id) || self.window_ms == 0 || self.window_ms > self.lease_ms {
            return Err(Reason::ExecutionUnknown);
        }
        let lease = Duration::from_millis(self.lease_ms);
        let window = Duration::from_millis(self.window_ms);
        // Start the clock before the request, not when its reply reaches us.
        let lease_end = sent.checked_add(lease).ok_or(Reason::ExecutionUnknown)?;
        let margin = (window / 10).min(Duration::from_millis(250));
        let end = sent + (window - margin);
        if Instant::now() >= end {
            return Err(Reason::WindowExpired);
        }
        Ok(Deadlines {
            renew: sent + (lease / 3).min(window / 3),
            lease: lease_end,
            window: end,
        })
    }
}

/// Retrying a lost handshake uses the exact same request_id and connection.
/// This helper is intentionally not used for operations with external effects.
async fn handshake<T: DeserializeOwned>(
    session: &SessionHandle,
    method: &str,
    mut params: Value,
) -> Result<T, Reason> {
    params["request_id"] = json!(new_id().map_err(|_| Reason::StorageUnavailable)?);
    let call =
        || super::super::client::call_rpc_with_timeout(session, method, params.clone(), TIMEOUT);
    let response = match call().await {
        Ok(response) => response,
        Err(_) if !session.is_closed() => call().await.map_err(|_| Reason::ExecutionUnknown)?,
        Err(_) => return Err(Reason::ExecutionUnknown),
    };
    decode_control_response(response)
}

pub(super) fn decode_control_response<T: DeserializeOwned>(
    response: RpcResponse,
) -> Result<T, Reason> {
    if response.jsonrpc != JSONRPC_VERSION || response.id.is_none() {
        return Err(Reason::ExecutionUnknown);
    }
    match (response.result, response.error) {
        (Some(value), None) => serde_json::from_value(value).map_err(|_| Reason::ExecutionUnknown),
        (None, Some(error)) => Err(error
            .data
            .and_then(|data| data.details)
            .and_then(|value| serde_json::from_value::<Details>(value).ok())
            .map_or(Reason::ExecutionUnknown, |d| d.reason)),
        _ => Err(Reason::ExecutionUnknown),
    }
}

pub struct Control {
    session: SessionHandle,
    pub(super) caps: Capabilities,
    pub(super) profile: String,
    pub(super) scope: Scope,
    pub(super) delivery: Delivery,
    deadlines: Deadlines,
    windows: std::collections::HashMap<Uuid, Instant>,
    lost: AtomicBool,
}

impl Control {
    pub(crate) async fn acquire(
        session: SessionHandle,
        machine: &str,
        profile: &str,
        domain_id: Uuid,
        runtime_id: Uuid,
    ) -> Result<Self, Reason> {
        if !ewe_core::turn_scheduler::valid_id(domain_id)
            || !ewe_core::turn_scheduler::valid_id(runtime_id)
            || machine.trim().is_empty()
            || profile.trim().is_empty()
        {
            return Err(Reason::InvalidSpec);
        }
        let caps = Capabilities::discover(&session, machine, profile, TIMEOUT).await?;
        if !caps.features.iter().any(|f| f == "control") {
            return Err(Reason::Unsupported);
        }
        let sent = Instant::now();
        let grant: Grant = handshake(&session, "agent.exec.control_acquire", json!({
            "machine_id":machine, "worker_store_id":caps.worker_store_id, "domain_id":domain_id, "runtime_id":runtime_id,
        })).await?;
        let deadlines = grant.deadlines(sent)?;
        let expires = Instant::now()
            .checked_add(Duration::from_millis(grant.window_ms))
            .ok_or(Reason::ExecutionUnknown)?;
        let generation = grant.control_generation.ok_or(Reason::ExecutionUnknown)?;
        let control_generation = parse_generation(&generation)?;
        let scope = Scope {
            machine_id: machine.into(),
            worker_store_id: caps.worker_store_id.clone(),
            domain_id: domain_id.to_string(),
            runtime_id: runtime_id.to_string(),
            control_generation: generation,
        };
        let delivery = Delivery {
            domain_id,
            runtime_id,
            control_generation,
            window_id: grant
                .window_id
                .parse()
                .map_err(|_| Reason::ExecutionUnknown)?,
        };
        Ok(Self {
            session,
            caps,
            profile: profile.into(),
            scope,
            delivery,
            deadlines,
            windows: [(delivery.window_id, expires)].into(),
            lost: AtomicBool::new(false),
        })
    }

    pub fn capabilities(&self) -> &Capabilities {
        &self.caps
    }
    pub fn renew_at(&self) -> Instant {
        self.deadlines.renew
    }

    pub(super) fn check(&self, write: bool) -> Result<(), Reason> {
        let now = Instant::now();
        if self.lost.load(Ordering::Acquire)
            || self.session.is_closed()
            || now >= self.deadlines.lease
        {
            return Err(Reason::StaleControl);
        }
        if write && now >= self.deadlines.window {
            return Err(Reason::WindowExpired);
        }
        Ok(())
    }

    pub async fn renew(&mut self) -> Result<(), Reason> {
        self.check(false)?;
        let sent = Instant::now();
        // An interrupted renewal must not enable further writes on an uncertain grant.
        self.lost.store(true, Ordering::Release);
        let grant: Grant = handshake(
            &self.session,
            "agent.exec.control_renew",
            json!({"scope":self.scope}),
        )
        .await?;
        let deadlines = grant.deadlines(sent)?;
        let window: Uuid = grant
            .window_id
            .parse()
            .map_err(|_| Reason::ExecutionUnknown)?;
        if grant.control_generation.is_some() || window == self.delivery.window_id {
            return Err(Reason::ExecutionUnknown);
        }
        let now = Instant::now();
        self.windows.retain(|_, end| *end > now);
        let end = now
            .checked_add(Duration::from_millis(grant.window_ms))
            .ok_or(Reason::ExecutionUnknown)?;
        self.windows.insert(window, end);
        self.delivery.window_id = window;
        self.deadlines = deadlines;
        self.lost.store(false, Ordering::Release);
        Ok(())
    }

    // A renewal does not invalidate earlier windows. Use the response time as
    // an upper bound, never the earlier client-side send cutoff.
    pub(super) fn window_closed(&self, old: Delivery, at: Instant) -> bool {
        old.domain_id == self.delivery.domain_id
            && (old.control_generation < self.delivery.control_generation
                || (old.control_generation == self.delivery.control_generation
                    && old.runtime_id == self.delivery.runtime_id
                    && self
                        .windows
                        .get(&old.window_id)
                        .is_none_or(|end| *end <= at)))
    }

    pub async fn release(&self) -> Result<(), Reason> {
        // Never reuse this grant, even when the release response is lost.
        self.lost.store(true, Ordering::Release);
        let reply: Released = handshake(
            &self.session,
            "agent.exec.control_release",
            json!({"scope":self.scope}),
        )
        .await?;
        if !reply.released {
            return Err(Reason::StaleControl);
        }
        Ok(())
    }

    pub(super) async fn send(&self, request: &Request) -> Result<Receipt, Details> {
        let unknown = |reason| request.details(reason, Outcome::Unknown);
        let window = match request {
            Request::Open(x) => Some(&x.window_id),
            Request::Close(x) => Some(&x.window_id),
            Request::Ack(x) => Some(&x.window_id),
            Request::Start(x) => Some(&x.window_id),
            Request::Cancel(x) => Some(&x.window_id),
            Request::PermissionReply(x) => Some(&x.window_id),
            Request::GetOperation(_) => None,
        };
        self.check(window.is_some()).map_err(unknown)?;
        if request.scope() != &self.scope {
            return Err(unknown(Reason::StaleControl));
        }
        if window.is_some_and(|id| *id != self.delivery.window_id.to_string()) {
            return Err(unknown(Reason::WindowExpired));
        }
        let result = request.call(&self.session, &self.caps, TIMEOUT).await;
        if let Err(error) = &result {
            self.check_loss(error.reason);
        }
        result
    }

    fn check_loss(&self, reason: Reason) {
        if matches!(
            reason,
            Reason::StaleControl | Reason::ControlConflict | Reason::StoreMismatch
        ) {
            self.lost.store(true, Ordering::Release);
        }
    }

    pub(super) async fn inspect(&self, binding: &Binding) -> Result<scheduler::Inspection, Reason> {
        self.query("agent.exec.inspect_session", json!({"binding": binding}))
            .await
    }

    async fn query<T: DeserializeOwned>(
        &self,
        method: &str,
        mut params: Value,
    ) -> Result<T, Reason> {
        self.check(false)?;
        params["scope"] = json!(self.scope);
        let response =
            super::super::client::call_rpc_with_timeout(&self.session, method, params, TIMEOUT)
                .await
                .map_err(|_| Reason::ExecutionUnknown)?;
        decode_control_response(response).inspect_err(|reason| self.check_loss(*reason))
    }
}

pub(super) fn parse_generation(value: &str) -> Result<u64, Reason> {
    let generation: u64 = value.parse().map_err(|_| Reason::ExecutionUnknown)?;
    if generation.to_string() != value {
        return Err(Reason::ExecutionUnknown);
    }
    Ok(generation)
}
