//! Redis ticket and capacity-reservation operations. Each attachment holds a
//! unique token so an earlier request cannot release a place or reservation
//! owned by a retry, and every placement reservation carries a bounded lease
//! that reconciles automatically on replica crash or node loss.

use serde::Serialize;

use super::{AdmissionConfig, AdmissionStats};
use crate::store::{Result, StoreError};

/// Default placement/waiter lease duration in milliseconds.
pub const DEFAULT_LEASE_MS: u64 = 15_000;

/// Active placement/waiter lease duration, overridable via `IH2_ADMISSION_LEASE_MS`
/// (500..=60_000 ms) for faster failure-recovery testing.
#[must_use]
pub fn lease_ms() -> u64 {
    std::env::var("IH2_ADMISSION_LEASE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(DEFAULT_LEASE_MS, |ms| ms.clamp(500, 60_000))
}

/// Candidate node capacity snapshot passed into atomic Redis reservation.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct CandidateCapacity<'a> {
    pub(crate) id: &'a str,
    pub(crate) free_slots: u32,
    /// Remaining allocatable cores, or `-1` when the node has no core cap.
    pub(crate) free_cores: i64,
}

#[derive(Clone)]
pub struct SharedAdmission {
    connection: redis::aio::ConnectionManager,
    key: String,
    lease_ms: u64,
}

impl SharedAdmission {
    pub(crate) fn new(connection: redis::aio::ConnectionManager, key: String) -> Self {
        Self {
            connection,
            key,
            lease_ms: lease_ms(),
        }
    }

    #[cfg(test)]
    fn with_lease_ms(mut self, ms: u64) -> Self {
        self.lease_ms = ms;
        self
    }

    pub(crate) fn lease_ms(&self) -> u64 {
        self.lease_ms
    }

    /// Read live queue depth, oldest active waiter, reserved cores, and expired
    /// tickets, reconciling dead-node reservations when `live_nodes` is given.
    pub(crate) async fn stats(&self, live_nodes: Option<&[String]>) -> Option<AdmissionStats> {
        let mut connection = self.connection.clone();
        let live_json = live_nodes
            .and_then(|n| serde_json::to_string(n).ok())
            .unwrap_or_default();
        let (tickets, waiting, oldest_ms, reserved_cores, expired_total): (
            usize,
            usize,
            u64,
            u64,
            u64,
        ) = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            redis::cmd("EVAL")
                .arg(include_str!("shared.lua"))
                .arg(1)
                .arg(&self.key)
                .arg("stats")
                .arg("")
                .arg("")
                .arg(0u64)
                .arg("")
                .arg(0usize)
                .arg(self.lease_ms)
                .arg(live_json)
                .arg("")
                .arg(0u32)
                .query_async(&mut connection),
        )
        .await
        .ok()?
        .ok()?;
        Some(AdmissionStats {
            tickets,
            waiting,
            oldest_ms,
            reserved_cores,
            expired_total,
        })
    }

    pub(crate) async fn join(
        &self,
        config: &AdmissionConfig,
        ticket: Option<&str>,
        holder: &str,
    ) -> Result<Option<SharedPlace>> {
        let mut place = SharedPlace {
            queue: self.clone(),
            ticket: ticket.unwrap_or_default().to_owned(),
            token: uuid::Uuid::new_v4().to_string(),
            ttl: config.ticket_ttl.as_millis().min(u128::from(u64::MAX)) as u64,
            attached: false,
        };
        let (id, _, _, _) = place
            .command("join", holder, config.max_queued, "", "", 0)
            .await?;
        if id.is_empty() {
            return Ok(None);
        }
        place.ticket = id;
        place.attached = true;
        Ok(Some(place))
    }
}

pub(crate) struct SharedPlace {
    queue: SharedAdmission,
    pub(crate) ticket: String,
    token: String,
    ttl: u64,
    attached: bool,
}

impl SharedPlace {
    async fn command(
        &self,
        action: &str,
        holder: &str,
        limit: usize,
        live_json: &str,
        cand_json: &str,
        cpus: u32,
    ) -> Result<(String, usize, bool, String)> {
        let mut connection = self.queue.connection.clone();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            redis::cmd("EVAL")
                .arg(include_str!("shared.lua"))
                .arg(1)
                .arg(&self.queue.key)
                .arg(action)
                .arg(&self.ticket)
                .arg(&self.token)
                .arg(self.ttl)
                .arg(holder)
                .arg(limit)
                .arg(self.queue.lease_ms)
                .arg(live_json)
                .arg(cand_json)
                .arg(cpus)
                .query_async::<(String, usize, bool, String)>(&mut connection),
        )
        .await
        .map_err(|_| StoreError("admission store timed out".into()))?;
        result.map_err(|error| StoreError(error.to_string()))
    }

    pub(crate) async fn poll(&self) -> Result<(usize, bool)> {
        let (_, position, front, _) = self.command("poll", "", 0, "", "", 0).await?;
        if position == 0 {
            return Err(StoreError("admission attachment expired".into()));
        }
        Ok((position, front))
    }

    /// Atomically claim the FIFO head and reserve `(1 slot, cpus cores)` on the
    /// first candidate node that has room after accounting for all live
    /// reservations in Redis, reconciling dead-node reservations against
    /// `live_nodes`.
    ///
    /// Returns `(position, is_front, reserved_node_id)`.
    pub(crate) async fn reserve(
        &self,
        live_nodes: &[String],
        candidates: &[CandidateCapacity<'_>],
        cpus: u32,
    ) -> Result<(usize, bool, Option<String>)> {
        let live_json = serde_json::to_string(live_nodes)
            .map_err(|e| StoreError(format!("encoding live nodes: {e}")))?;
        let cand_json = serde_json::to_string(candidates)
            .map_err(|e| StoreError(format!("encoding candidates: {e}")))?;
        let (_, position, front, node) = self
            .command("reserve", "", 0, &live_json, &cand_json, cpus)
            .await?;
        if position == 0 {
            return Err(StoreError("admission attachment expired".into()));
        }
        let reserved = (!node.is_empty()).then_some(node);
        Ok((position, front, reserved))
    }

    #[cfg(test)]
    pub(crate) async fn claim(&self) -> Result<bool> {
        let (_, position, front, _) = self.command("claim", "", 0, "", "", 0).await?;
        if position == 0 {
            return Err(StoreError("admission attachment expired".into()));
        }
        Ok(front)
    }

    pub(crate) async fn yield_placement(&self) -> Result<()> {
        let (_, position, _, _) = self.command("yield", "", 0, "", "", 0).await?;
        if position == 0 {
            return Err(StoreError("admission attachment expired".into()));
        }
        Ok(())
    }

    pub(crate) async fn release(&mut self, finished: bool) -> Result<bool> {
        let action = if finished { "finish" } else { "detach" };
        let (_, position, _, _) = self.command(action, "", 0, "", "", 0).await?;
        self.attached = false;
        Ok(position > 0)
    }

    /// Drop this handle WITHOUT notifying Redis, simulating an abrupt `SIGKILL`
    /// of the control-plane replica mid-placement.
    #[cfg(test)]
    fn simulate_crash(mut self) {
        self.attached = false;
    }
}

impl Drop for SharedPlace {
    fn drop(&mut self) {
        if !self.attached {
            return;
        }
        let detached = Self {
            queue: self.queue.clone(),
            token: std::mem::take(&mut self.token),
            ticket: std::mem::take(&mut self.ticket),
            ttl: self.ttl,
            attached: false,
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = detached.command("detach", "", 0, "", "", 0).await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    async fn test_queue(lease_ms: u64) -> Option<SharedAdmission> {
        let url = std::env::var("IH2_TEST_REDIS").ok()?;
        let store = crate::store::open(&url, &format!("admission-test-{}", uuid::Uuid::new_v4()))
            .await
            .unwrap();
        Some(store.shared_admission().unwrap().with_lease_ms(lease_ms))
    }

    #[tokio::test]
    async fn a_retry_cannot_steal_an_in_flight_placement() {
        let Some(queue) = test_queue(15_000).await else {
            eprintln!("skipped: IH2_TEST_REDIS is unset");
            return;
        };
        let config = AdmissionConfig::waiting(Duration::from_secs(1));
        let mut oldest = queue.join(&config, None, "alice").await.unwrap().unwrap();
        let ticket = oldest.ticket.clone();
        oldest.release(false).await.unwrap();
        let mut next = queue.join(&config, None, "bob").await.unwrap().unwrap();
        assert!(next.claim().await.unwrap());

        let mut retry = queue
            .join(&config, Some(&ticket), "alice")
            .await
            .unwrap()
            .unwrap();
        let mut outsider = queue
            .join(&config, Some(&ticket), "bob")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retry.ticket, ticket);
        assert_ne!(outsider.ticket, ticket);
        assert!(!retry.claim().await.unwrap());
        assert_eq!(queue.stats(None).await.unwrap().waiting, 3);

        next.yield_placement().await.unwrap();
        assert!(retry.claim().await.unwrap());
        assert!(!next.claim().await.unwrap());
        retry.release(true).await.unwrap();
        assert!(next.claim().await.unwrap());
        next.release(true).await.unwrap();
        outsider.release(true).await.unwrap();
        let stats = queue.stats(None).await.unwrap();
        assert_eq!(
            (stats.tickets, stats.waiting, stats.reserved_cores),
            (0, 0, 0)
        );
    }

    #[tokio::test]
    async fn shared_reservations_enforce_cores_reconcile_crashes_and_node_loss_and_count_expiry() {
        let Some(queue) = test_queue(250).await else {
            eprintln!("skipped: IH2_TEST_REDIS is unset");
            return;
        };
        let mut config = AdmissionConfig::waiting(Duration::from_secs(1));
        config.ticket_ttl = Duration::from_millis(200);

        let live = vec!["node-a".to_string()];
        let cap = |slots, cores| {
            vec![CandidateCapacity {
                id: "node-a",
                free_slots: slots,
                free_cores: cores,
            }]
        };

        // 1. Atomic reservation claims 3 of 4 cores on node-a and exposes reserved_cores.
        let crasher = queue.join(&config, None, "alice").await.unwrap().unwrap();
        let mut waiter = queue.join(&config, None, "bob").await.unwrap().unwrap();
        let (_, front, reserved) = crasher.reserve(&live, &cap(4, 4), 3).await.unwrap();
        assert!(front);
        assert_eq!(reserved.as_deref(), Some("node-a"));
        assert_eq!(queue.stats(Some(&live)).await.unwrap().reserved_cores, 3);
        // Waiter cannot overtake while crasher holds the dispatch reservation.
        let (_, w_front, w_res) = waiter.reserve(&live, &cap(4, 4), 1).await.unwrap();
        assert!(!w_front && w_res.is_none());

        // 2. Simulate abrupt replica SIGKILL (no detach/finish): while waiter keeps
        // renewing its own lease, crasher's lease expires after 250ms, freeing both
        // its reservation and FIFO head without oversubscription or leaks.
        crasher.simulate_crash();
        tokio::time::sleep(Duration::from_millis(140)).await;
        let _ = waiter.poll().await.unwrap();
        tokio::time::sleep(Duration::from_millis(160)).await;
        let (_, w_front, w_res) = waiter.reserve(&live, &cap(4, 4), 2).await.unwrap();
        assert!(w_front && w_res.as_deref() == Some("node-a"));
        assert_eq!(queue.stats(Some(&live)).await.unwrap().reserved_cores, 2);

        // 3. Node loss: passing empty live_nodes reconciles and drops the reservation immediately.
        let stats_after_loss = queue.stats(Some(&[])).await.unwrap();
        assert_eq!(stats_after_loss.reserved_cores, 0);
        waiter.release(true).await.unwrap();

        // 4. Detached ticket expiry past TTL increments expired_total.
        let mut doomed = queue.join(&config, None, "carol").await.unwrap().unwrap();
        doomed.release(false).await.unwrap();
        tokio::time::sleep(Duration::from_millis(260)).await;
        let final_stats = queue.stats(Some(&live)).await.unwrap();
        assert_eq!(final_stats.tickets, 0);
        assert!(
            final_stats.expired_total >= 1,
            "expired_total should count expired detached tickets: {final_stats:?}"
        );
    }
}
