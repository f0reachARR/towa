//! The stream of changes, in revision order.
//!
//! The history is kept in memory only. After a restart it is empty, so any
//! `from_revision` older than the current revision is answered with
//! `REVISION_EXPIRED` and the caller starts again from `GetState`.

use std::collections::VecDeque;
use std::sync::Arc;

use tokio::sync::broadcast;
use towa_node_proto::v1::Event;

/// One copy of each event, shared by the history and every watcher.
pub type SharedEvent = Arc<Event>;

pub struct EventLog {
    history: VecDeque<SharedEvent>,
    capacity: usize,
    /// The revision current when the history started (nothing at or before
    /// it is in the history).
    base: u64,
    tx: broadcast::Sender<SharedEvent>,
}

/// What a watcher gets: the events it missed, then the live stream.
pub struct Subscription {
    pub backlog: Vec<SharedEvent>,
    pub live: broadcast::Receiver<SharedEvent>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Expired;

impl EventLog {
    pub fn new(current_revision: u64, capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity.max(16));
        EventLog {
            history: VecDeque::with_capacity(capacity),
            capacity,
            base: current_revision,
            tx,
        }
    }

    /// Adds an event. Events must come in increasing revision order.
    pub fn push(&mut self, event: Event) {
        debug_assert!(
            self.history.back().map_or(self.base, |e| e.revision) < event.revision,
            "events out of order"
        );
        if self.history.len() == self.capacity
            && let Some(old) = self.history.pop_front()
        {
            self.base = old.revision;
        }
        let event = Arc::new(event);
        self.history.push_back(event.clone());
        let _ = self.tx.send(event);
    }

    /// Events after `from_revision`, and the live stream after them. Called
    /// with the log locked, so nothing is lost between the two.
    pub fn subscribe(&self, from_revision: u64) -> Result<Subscription, Expired> {
        if from_revision < self.base {
            return Err(Expired);
        }
        let backlog = self
            .history
            .iter()
            .filter(|e| e.revision > from_revision)
            .cloned()
            .collect();
        Ok(Subscription {
            backlog,
            live: self.tx.subscribe(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(revision: u64) -> Event {
        Event {
            revision,
            object: None,
        }
    }

    #[test]
    fn backlog_then_live() {
        let mut log = EventLog::new(10, 4);
        log.push(ev(11));
        log.push(ev(12));
        let mut sub = log.subscribe(11).unwrap();
        assert_eq!(
            sub.backlog.iter().map(|e| e.revision).collect::<Vec<_>>(),
            vec![12]
        );
        log.push(ev(13));
        assert_eq!(sub.live.try_recv().unwrap().revision, 13);
    }

    #[test]
    fn too_old_is_expired() {
        let mut log = EventLog::new(10, 2);
        assert_eq!(log.subscribe(9).err(), Some(Expired));
        assert!(log.subscribe(10).is_ok());
        log.push(ev(11));
        log.push(ev(12));
        log.push(ev(13)); // drops 11
        assert_eq!(log.subscribe(10).err(), Some(Expired));
        assert!(log.subscribe(11).is_ok());
    }
}
