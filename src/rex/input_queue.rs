use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

pub const MAX_IN_FLIGHT: usize = 64;
pub const INPUT_STALL_TIMEOUT: Duration = Duration::from_secs(8);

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
    stalled: bool,
}

impl InputQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_stalled(&self) -> bool {
        self.stalled
    }

    pub fn in_flight_len(&self) -> usize {
        self.in_flight.len()
    }

    pub fn can_accept(&self) -> bool {
        self.in_flight.len() < MAX_IN_FLIGHT
    }

    pub fn push(&mut self, rx: oneshot::Receiver<String>, now: Instant) -> bool {
        if !self.can_accept() {
            return false;
        }
        self.in_flight.push_back(InFlight { sent_at: now, rx });
        true
    }

    /// Drain all completed replies and check whether the oldest unanswered request exceeded
    /// [`INPUT_STALL_TIMEOUT`]. Returns `true` if a new stall occurred on this poll.
    pub fn poll_completions(&mut self, now: Instant) -> bool {
        while let Some(front) = self.in_flight.front_mut() {
            match front.rx.try_recv() {
                Ok(_reply) => {
                    self.in_flight.pop_front();
                    self.stalled = false;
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
            let newly_stalled = !self.stalled;
            self.stalled = true;
            return newly_stalled;
        }
        false
    }

    pub fn clear_on_disconnect(&mut self) {
        self.in_flight.clear();
        self.stalled = false;
    }

    /// Next deadline at which the oldest in-flight request will time out, if any.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.in_flight
            .front()
            .map(|entry| entry.sent_at + INPUT_STALL_TIMEOUT)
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

        senders.remove(0).send("{}".to_owned()).unwrap();
        assert!(!q.poll_completions(now));
        assert_eq!(q.in_flight_len(), MAX_IN_FLIGHT - 1);
        assert!(!q.is_stalled());
    }

    #[test]
    fn stalls_and_clears_without_replay_after_timeout() {
        let mut q = InputQueue::new();
        let t0 = Instant::now();
        let (_tx, rx) = oneshot::channel();
        assert!(q.push(rx, t0));
        assert!(!q.poll_completions(t0 + Duration::from_secs(7)));
        assert!(!q.is_stalled());
        assert!(q.poll_completions(t0 + Duration::from_secs(8)));
        assert!(q.is_stalled());
        assert_eq!(q.in_flight_len(), 0);
    }
}
