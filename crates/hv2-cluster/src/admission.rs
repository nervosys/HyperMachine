//! First in, first out admission for creates the cluster has no room for.
//!
//! Without a queue, a create that finds every node full is answered 503 at
//! once and the client decides when to try again, so under load the
//! sandboxes go to whoever retries fastest. With one, that create waits in
//! line instead: when room appears, the oldest waiting create is tried
//! first.
//!
//! What a place in line is:
//!
//! - **A ticket.** Each waiting create holds one, numbered in arrival order.
//!   Only the oldest create still *waiting* (its request open) may try the
//!   nodes; the rest wait for it to land or leave.
//! - **Bounded waiting.** A request waits at most [`AdmissionConfig::max_wait`].
//!   Then it is answered 503 with its ticket (in [`QUEUE_TICKET_HEADER`] and
//!   the body), and the ticket keeps its place for
//!   [`AdmissionConfig::ticket_ttl`]. A retry that sends the ticket back
//!   resumes that place, ahead of everyone who came after it.
//! - **Leaving does not block.** A ticket whose request has gone (timed out,
//!   or the client hung up) keeps its number but is passed over while
//!   nobody is waiting on it, so one absent client cannot stall the line.
//!   It is forgotten once its time to live runs out.
//! - **Bounded length.** At most [`AdmissionConfig::max_queued`] tickets are
//!   held at once; past that, a create is refused at once with no ticket,
//!   as without a queue.
//!
//! The line is strict: the oldest waiting create goes first even when it
//! asks for a template only full nodes offer and a younger one could land
//! elsewhere. That is the price of an order clients can rely on.
//!
//! The memory queue belongs to one control plane. Redis-backed control
//! planes use the shared queue and keep placement capacity on the nodes.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::sync::Notify;

#[doc(hidden)]
pub mod shared;

/// The header a create sends to resume its place in line, and that a
/// create which ran out of waiting time is answered with.
pub const QUEUE_TICKET_HEADER: &str = "x-hm-queue-ticket";

/// The longest an operator may let one request wait.
pub const MAX_WAIT_LIMIT: Duration = Duration::from_secs(600);

/// How the line behaves.
#[derive(Debug, Clone)]
pub struct AdmissionConfig {
    /// How long one request waits for room before it is answered 503 with
    /// its ticket. Keep it below clients' own request timeouts.
    pub max_wait: Duration,
    /// How many tickets may be held at once.
    pub max_queued: usize,
    /// How long a ticket whose request has gone keeps its place.
    pub ticket_ttl: Duration,
    /// How often the create at the front of the line looks for room again.
    pub poll: Duration,
}

impl AdmissionConfig {
    /// A line whose requests wait up to `max_wait`, with the other limits at
    /// their defaults: 1,024 tickets, kept 60 seconds, the front looking
    /// again every 250 ms.
    #[must_use]
    pub fn waiting(max_wait: Duration) -> Self {
        Self {
            max_wait,
            max_queued: 1024,
            ticket_ttl: Duration::from_secs(60),
            poll: Duration::from_millis(250),
        }
    }

    /// Check the limits an operator gave.
    ///
    /// # Errors
    ///
    /// A zero or over-long wait, no room for a ticket, a zero time to live,
    /// or a zero poll interval.
    pub fn validate(&self) -> Result<(), String> {
        if self.max_wait.is_zero() || self.max_wait > MAX_WAIT_LIMIT {
            return Err(format!(
                "the admission wait must be 1 to {} seconds",
                MAX_WAIT_LIMIT.as_secs()
            ));
        }
        if self.max_queued == 0 {
            return Err("the admission queue must hold at least one ticket".into());
        }
        if self.ticket_ttl.is_zero() {
            return Err("an admission ticket must live at least one second".into());
        }
        if self.poll.is_zero() {
            return Err("the admission poll interval must not be zero".into());
        }
        Ok(())
    }
}

/// The line of creates waiting for room.
pub struct AdmissionQueue {
    config: AdmissionConfig,
    state: Mutex<State>,
    /// Woken whenever the front of the line may have changed.
    changed: Notify,
}

/// Live snapshot of an admission queue (local or Redis-backed) for `/metrics`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AdmissionStats {
    /// Held tickets (active waiters + detached tickets kept for retry).
    pub tickets: usize,
    /// Requests currently waiting on an active ticket.
    pub waiting: usize,
    /// Age of the oldest active waiter in milliseconds.
    pub oldest_ms: u64,
    /// CPU cores currently reserved for in-flight placements.
    pub reserved_cores: u64,
    /// Total tickets that expired past their TTL without completing.
    pub expired_total: u64,
}

struct State {
    /// The next ticket's number.
    next: u64,
    /// Every held ticket, oldest first.
    tickets: VecDeque<Ticket>,
    /// Cumulative tickets dropped past `ticket_ttl`.
    expired_total: u64,
}

struct Ticket {
    id: String,
    number: u64,
    /// Whose it is, so a ticket sent back by someone else is not theirs.
    holder: String,
    /// When the ticket first entered the queue.
    enqueued_at: Instant,
    /// A request is waiting on it now.
    attached: bool,
    /// When its request went, if it has.
    detached_at: Option<Instant>,
}

/// The line is full: the create is refused with no ticket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueFull;

impl AdmissionQueue {
    /// An empty line.
    #[must_use]
    pub fn new(config: AdmissionConfig) -> Arc<Self> {
        Arc::new(Self {
            config,
            state: Mutex::new(State {
                next: 1,
                tickets: VecDeque::new(),
                expired_total: 0,
            }),
            changed: Notify::new(),
        })
    }

    /// How the line was configured.
    #[must_use]
    pub fn config(&self) -> &AdmissionConfig {
        &self.config
    }

    /// How many tickets are held, waiting or not.
    #[must_use]
    pub fn len(&self) -> usize {
        let mut state = self.state.lock();
        self.prune(&mut state, Instant::now());
        state.tickets.len()
    }

    /// No ticket is held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many requests are waiting on their tickets now.
    #[must_use]
    pub fn waiting(&self) -> usize {
        self.stats().waiting
    }

    /// Snapshot of queue depth, oldest active wait, and expired tickets.
    #[must_use]
    pub fn stats(&self) -> AdmissionStats {
        let now = Instant::now();
        let mut state = self.state.lock();
        self.prune(&mut state, now);
        let mut waiting = 0usize;
        let mut oldest_ms = 0u64;
        for t in &state.tickets {
            if t.attached {
                waiting += 1;
                let age = now.saturating_duration_since(t.enqueued_at).as_millis() as u64;
                oldest_ms = oldest_ms.max(age);
            }
        }
        AdmissionStats {
            tickets: state.tickets.len(),
            waiting,
            oldest_ms,
            reserved_cores: 0,
            expired_total: state.expired_total,
        }
    }

    /// Take a place in line for `holder`: the place `ticket` names, if it is
    /// still held, is `holder`'s and nobody is waiting on it; a new place at
    /// the back otherwise.
    ///
    /// # Errors
    ///
    /// [`QueueFull`] when a new place is needed and the line is full.
    pub fn join(self: &Arc<Self>, ticket: Option<&str>, holder: &str) -> Result<Place, QueueFull> {
        let mut state = self.state.lock();
        self.prune(&mut state, Instant::now());
        if let Some(id) = ticket {
            if let Some(held) = state
                .tickets
                .iter_mut()
                .find(|t| t.id == id && t.holder == holder && !t.attached)
            {
                held.attached = true;
                held.detached_at = None;
                return Ok(Place {
                    queue: Arc::clone(self),
                    id: held.id.clone(),
                    done: false,
                });
            }
        }
        if state.tickets.len() >= self.config.max_queued {
            return Err(QueueFull);
        }
        let number = state.next;
        state.next += 1;
        let id = uuid::Uuid::new_v4().to_string();
        state.tickets.push_back(Ticket {
            id: id.clone(),
            number,
            holder: holder.to_string(),
            enqueued_at: Instant::now(),
            attached: true,
            detached_at: None,
        });
        Ok(Place {
            queue: Arc::clone(self),
            id,
            done: false,
        })
    }

    /// Forget tickets whose requests went longer ago than their time to live.
    fn prune(&self, state: &mut State, now: Instant) {
        let ttl = self.config.ticket_ttl;
        let before = state.tickets.len();
        state
            .tickets
            .retain(|t| t.detached_at.is_none_or(|at| now.duration_since(at) < ttl));
        let removed = before.saturating_sub(state.tickets.len());
        if removed > 0 {
            state.expired_total = state.expired_total.saturating_add(removed as u64);
            self.changed.notify_waiters();
        }
    }
}

/// A create's place in line. Dropped without [`Place::finish`], the place is
/// kept for the ticket's time to live and passed over meanwhile.
pub struct Place {
    queue: Arc<AdmissionQueue>,
    id: String,
    done: bool,
}

impl Place {
    /// The ticket naming this place.
    #[must_use]
    pub fn ticket(&self) -> &str {
        &self.id
    }

    /// Where this place stands: 1 at the front, counting every held ticket
    /// ahead of it, waiting or not.
    #[must_use]
    pub fn position(&self) -> usize {
        let state = self.queue.state.lock();
        state
            .tickets
            .iter()
            .position(|t| t.id == self.id)
            .map_or(1, |ahead| ahead + 1)
    }

    /// No waiting request holds an older ticket.
    #[must_use]
    pub fn is_front(&self) -> bool {
        let mut state = self.queue.state.lock();
        self.queue.prune(&mut state, Instant::now());
        let Some(mine) = state.tickets.iter().find(|t| t.id == self.id) else {
            return true;
        };
        let number = mine.number;
        !state
            .tickets
            .iter()
            .any(|t| t.attached && t.number < number)
    }

    /// Wait until this place is at the front, or until `deadline`. True when
    /// it is at the front.
    pub async fn wait_for_front(&self, deadline: Instant) -> bool {
        loop {
            // Registered before the check, so a change between the check and
            // the wait is not missed.
            let changed = self.queue.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.is_front() {
                return true;
            }
            // The front's request may vanish without a word only by its time
            // to live running out, which no one announces: look again at
            // least that often.
            let tick = Instant::now() + self.queue.config.poll;
            let until = deadline.min(tick);
            tokio::select! {
                () = changed => {}
                () = tokio::time::sleep_until(until.into()) => {}
            }
            if Instant::now() >= deadline {
                return self.is_front();
            }
        }
    }

    /// At the front but with no room: wait one poll interval before looking
    /// again, or until `deadline`. False when the deadline has passed.
    pub async fn wait_for_room(&self, deadline: Instant) -> bool {
        let until = deadline.min(Instant::now() + self.queue.config.poll);
        tokio::time::sleep_until(until.into()).await;
        Instant::now() < deadline
    }

    /// The create landed, or failed for a reason waiting will not mend: give
    /// up the place.
    pub fn finish(mut self) {
        self.done = true;
        let mut state = self.queue.state.lock();
        state.tickets.retain(|t| t.id != self.id);
        drop(state);
        self.queue.changed.notify_waiters();
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let mut state = self.queue.state.lock();
        if let Some(ticket) = state.tickets.iter_mut().find(|t| t.id == self.id) {
            ticket.attached = false;
            ticket.detached_at = Some(Instant::now());
        }
        drop(state);
        self.queue.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue(max_queued: usize, ttl: Duration) -> Arc<AdmissionQueue> {
        AdmissionQueue::new(AdmissionConfig {
            max_wait: Duration::from_secs(5),
            max_queued,
            ticket_ttl: ttl,
            poll: Duration::from_millis(10),
        })
    }

    #[test]
    fn only_the_oldest_waiting_ticket_is_at_the_front() {
        let q = queue(8, Duration::from_secs(60));
        let a = q.join(None, "x").unwrap();
        let b = q.join(None, "x").unwrap();
        let c = q.join(None, "x").unwrap();
        assert!(a.is_front());
        assert!(!b.is_front());
        assert!(!c.is_front());
        assert_eq!((a.position(), b.position(), c.position()), (1, 2, 3));
        a.finish();
        assert!(b.is_front());
        assert!(!c.is_front());
        assert_eq!(b.position(), 1);
    }

    #[test]
    fn a_ticket_whose_request_went_is_passed_over_but_keeps_its_place() {
        let q = queue(8, Duration::from_secs(60));
        let a = q.join(None, "x").unwrap();
        let ticket = a.ticket().to_string();
        let b = q.join(None, "y").unwrap();
        drop(a);
        // Nobody waits on a's ticket, so b may go.
        assert!(b.is_front());
        // a comes back with its ticket: ahead of b again.
        let a = q.join(Some(&ticket), "x").unwrap();
        assert_eq!(a.ticket(), ticket);
        assert!(a.is_front());
        assert!(!b.is_front());
        assert_eq!(b.position(), 2);
    }

    #[test]
    fn a_ticket_sent_back_by_someone_else_is_a_new_arrival() {
        let q = queue(8, Duration::from_secs(60));
        let a = q.join(None, "x").unwrap();
        let ticket = a.ticket().to_string();
        let _b = q.join(None, "y").unwrap();
        drop(a);
        let thief = q.join(Some(&ticket), "z").unwrap();
        assert_ne!(thief.ticket(), ticket);
        assert_eq!(thief.position(), 3);
    }

    #[test]
    fn a_ticket_already_in_use_cannot_be_taken_twice() {
        let q = queue(8, Duration::from_secs(60));
        let a = q.join(None, "x").unwrap();
        let again = q.join(Some(a.ticket()), "x").unwrap();
        assert_ne!(again.ticket(), a.ticket());
    }

    #[test]
    fn an_abandoned_ticket_is_forgotten_after_its_time_to_live() {
        let q = queue(8, Duration::from_millis(20));
        let a = q.join(None, "x").unwrap();
        let ticket = a.ticket().to_string();
        drop(a);
        assert_eq!(q.len(), 1);
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(q.len(), 0);
        let back = q.join(Some(&ticket), "x").unwrap();
        assert_ne!(back.ticket(), ticket);
    }

    #[test]
    fn a_full_line_refuses_new_arrivals_but_not_returning_ones() {
        let q = queue(2, Duration::from_secs(60));
        let a = q.join(None, "x").unwrap();
        let _b = q.join(None, "x").unwrap();
        assert_eq!(q.join(None, "x").err(), Some(QueueFull));
        let ticket = a.ticket().to_string();
        drop(a);
        assert!(q.join(Some(&ticket), "x").is_ok());
    }

    #[test]
    fn limits_are_checked() {
        assert!(AdmissionConfig::waiting(Duration::from_secs(30))
            .validate()
            .is_ok());
        assert!(AdmissionConfig::waiting(Duration::ZERO).validate().is_err());
        assert!(
            AdmissionConfig::waiting(MAX_WAIT_LIMIT + Duration::from_secs(1))
                .validate()
                .is_err()
        );
        let mut c = AdmissionConfig::waiting(Duration::from_secs(1));
        c.max_queued = 0;
        assert!(c.validate().is_err());
    }

    #[tokio::test]
    async fn the_next_in_line_is_woken_when_the_front_finishes() {
        let q = queue(8, Duration::from_secs(60));
        let a = q.join(None, "x").unwrap();
        let b = q.join(None, "x").unwrap();
        let waiter = tokio::spawn(async move {
            let front = b
                .wait_for_front(Instant::now() + Duration::from_secs(5))
                .await;
            (front, b)
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!waiter.is_finished());
        a.finish();
        let (front, _b) = waiter.await.unwrap();
        assert!(front);
    }

    #[tokio::test]
    async fn waiting_for_the_front_gives_up_at_the_deadline() {
        let q = queue(8, Duration::from_secs(60));
        let _a = q.join(None, "x").unwrap();
        let b = q.join(None, "x").unwrap();
        let started = Instant::now();
        assert!(!b.wait_for_front(started + Duration::from_millis(50)).await);
        assert!(started.elapsed() >= Duration::from_millis(50));
    }
}
