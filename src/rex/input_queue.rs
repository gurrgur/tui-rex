use crate::rex::transport::parse_detached_response;
use serde_json::Value;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

pub const MAX_IN_FLIGHT: usize = 64;
pub const INPUT_STALL_TIMEOUT: Duration = Duration::from_secs(8);
pub const STALL_AUTO_CLEAR: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct InFlight {
    sent_at: Instant,
    rx: oneshot::Receiver<String>,
}

/// Bounded fire-and-forward queue for `client.key` and `block.event` calls.
///
/// Never awaits a single keystroke synchronously (Rex Lua handlers may run up to 5 s).
/// Aborts wedged input after [`INPUT_STALL_TIMEOUT`] and never replays dropped/failed keys.
#[derive(Default)]
pub struct InputQueue {
    in_flight: VecDeque<InFlight>,
    stalled_since: Option<Instant>,
    pub dropped_count: u64,
}

impl InputQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_stalled(&self) -> bool {
        self.stalled_since.is_some()
    }

    pub fn in_flight_len(&self) -> usize {
        self.in_flight.len()
    }

    pub fn can_accept(&self) -> bool {
        self.in_flight.len() < MAX_IN_FLIGHT
    }

    pub fn mark_dropped(&mut self, now: Instant) {
        self.dropped_count = self.dropped_count.saturating_add(1);
        self.stalled_since = Some(now);
    }

    pub fn push(&mut self, rx: oneshot::Receiver<String>, now: Instant) -> bool {
        if !self.can_accept() {
            self.mark_dropped(now);
            return false;
        }
        self.in_flight.push_back(InFlight { sent_at: now, rx });
        true
    }

    /// Drain all completed replies and check whether the oldest unanswered request exceeded
    /// [`INPUT_STALL_TIMEOUT`]. Returns `true` if `is_stalled()` changed.
    pub fn poll_completions(&mut self, now: Instant) -> bool {
        let was_stalled = self.is_stalled();

        while let Some(front) = self.in_flight.front_mut() {
            match front.rx.try_recv() {
                Ok(reply) => {
                    self.in_flight.pop_front();
                    if parse_detached_response::<Value>(&reply).is_ok() {
                        self.stalled_since = None;
                    } else {
                        self.stalled_since = Some(now);
                    }
                }
                Err(oneshot::error::TryRecvError::Closed) => {
                    self.in_flight.pop_front();
                }
                Err(oneshot::error::TryRecvError::Empty) => break,
            }
        }

        if let Some(oldest) = self.in_flight.front()
            && now.duration_since(oldest.sent_at) >= INPUT_STALL_TIMEOUT
        {
            // Abort wedged entries without replaying them.
            self.in_flight.clear();
            self.stalled_since = Some(now);
        } else if self.in_flight.is_empty()
            && let Some(since) = self.stalled_since
            && now.duration_since(since) >= STALL_AUTO_CLEAR
        {
            self.stalled_since = None;
        }

        was_stalled != self.is_stalled()
    }

    pub fn clear_on_disconnect(&mut self) {
        self.in_flight.clear();
        self.stalled_since = None;
    }

    /// Next deadline at which the oldest in-flight request times out or the stall chip expires.
    pub fn next_deadline(&self) -> Option<Instant> {
        let in_flight_dl = self
            .in_flight
            .front()
            .map(|entry| entry.sent_at + INPUT_STALL_TIMEOUT);
        let clear_dl = self
            .in_flight
            .is_empty()
            .then_some(self.stalled_since.map(|s| s + STALL_AUTO_CLEAR))
            .flatten();
        match (in_flight_dl, clear_dl) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_max_in_flight_and_drains_in_order() {
        let mut q = InputQueue::new();
        let now = Instant::now();
        let mut senders = Vec::new();
        for _ in 0..MAX_IN_FLIGHT {
            let (tx, rx) = oneshot::channel();
            assert!(q.push(rx, now));
            senders.push(tx);
        }
        let (_tx_extra, rx_extra) = oneshot::channel();
        assert!(!q.push(rx_extra, now));
        assert!(q.is_stalled());
        assert_eq!(q.dropped_count, 1);

        senders
            .remove(0)
            .send(r#"{"payload":{"handled":false}}"#.to_owned())
            .unwrap();
        assert!(q.poll_completions(now));
        assert_eq!(q.in_flight_len(), MAX_IN_FLIGHT - 1);
        assert!(!q.is_stalled());
    }

    #[test]
    fn stalls_and_auto_clears_after_quiet_period() {
        let mut q = InputQueue::new();
        let t0 = Instant::now();
        let (_tx, rx) = oneshot::channel();
        assert!(q.push(rx, t0));
        assert!(!q.poll_completions(t0 + Duration::from_secs(7)));
        assert!(!q.is_stalled());
        let t_stall = t0 + Duration::from_secs(8);
        assert!(q.poll_completions(t_stall));
        assert!(q.is_stalled());
        assert_eq!(q.in_flight_len(), 0);
        assert!(q.poll_completions(t_stall + STALL_AUTO_CLEAR));
        assert!(!q.is_stalled());
    }
}
