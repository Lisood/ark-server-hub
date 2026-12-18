//! Event stream history and coalesced subscriber queues (host interface contract).

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::num::NonZeroUsize;

use serde::{Deserialize, Serialize};

use super::{new_id, Random};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum StreamId {
    Notices,
    Console(String),
    Chat(String),
    Jobs,
    Audit,
}

/// The last sequence observed by the client, or zero before the first line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub epoch: String,
    pub sequence: u64,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Line<T> {
    pub sequence: u64,
    pub value: T,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum StreamRead<'a, T, S> {
    Lines { cursor: Cursor, lines: Vec<&'a Line<T>> },
    Gap { cursor: Cursor, lowest_sequence: u64, snapshot: S },
}

pub struct Streams<T> {
    epoch: String,
    capacity: NonZeroUsize,
    streams: HashMap<StreamId, VecDeque<Line<T>>>,
    /// Last sequence of each removed stream, so a reused id never restarts its numbering in this epoch.
    removed: HashMap<StreamId, u64>,
}

impl<T> Streams<T> {
    pub fn new(random: &dyn Random, capacity: NonZeroUsize) -> Self {
        Self {
            epoch: new_id(random),
            capacity,
            streams: HashMap::new(),
            removed: HashMap::new(),
        }
    }

    /// Drop a retired stream's history (a removed profile's console and chat).
    pub fn remove_stream(&mut self, stream: &StreamId) {
        if let Some(last) = self.streams.remove(stream).and_then(|lines| lines.back().map(|line| line.sequence)) {
            self.removed.insert(stream.clone(), last);
        }
    }

    fn last_sequence(&self, stream: &StreamId) -> u64 {
        match self.streams.get(stream).and_then(VecDeque::back) {
            Some(line) => line.sequence,
            None => self.removed.get(stream).copied().unwrap_or(0),
        }
    }

    pub fn push(&mut self, stream: StreamId, value: T) -> Cursor {
        let sequence = self.last_sequence(&stream) + 1;
        let lines = self.streams.entry(stream).or_default();
        if lines.len() == self.capacity.get() {
            lines.pop_front();
        }
        lines.push_back(Line { sequence, value });
        Cursor {
            epoch: self.epoch.clone(),
            sequence,
        }
    }

    pub fn cursor(&self, stream: &StreamId) -> Cursor {
        Cursor {
            epoch: self.epoch.clone(),
            sequence: self.last_sequence(stream),
        }
    }

    pub fn read<S>(&self, stream: &StreamId, after: &Cursor, snapshot: impl FnOnce() -> S) -> StreamRead<'_, T, S> {
        let history = self.streams.get(stream);
        let lowest_sequence = history
            .and_then(VecDeque::front)
            .map_or_else(|| self.last_sequence(stream) + 1, |line| line.sequence);
        let cursor = self.cursor(stream);
        if after.epoch != cursor.epoch || after.sequence < lowest_sequence - 1 || after.sequence > cursor.sequence {
            return StreamRead::Gap {
                cursor,
                lowest_sequence,
                snapshot: snapshot(),
            };
        }
        let skip = (after.sequence - (lowest_sequence - 1)) as usize;
        let lines = history.into_iter().flatten().skip(skip).collect();
        StreamRead::Lines { cursor, lines }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SubscriberId(u64);

#[derive(Debug, PartialEq, Eq)]
pub enum DeltaPoll<K: Eq + Hash, V> {
    Idle,
    Deltas(HashMap<K, V>),
    ResyncRequired,
}

/// State owned by the event loop. Clients process returned batches outside this queue.
pub struct DeltaSubscribers<K, V> {
    capacity: NonZeroUsize,
    next_id: u64,
    queues: HashMap<SubscriberId, HashMap<K, V>>,
    #[cfg(test)]
    publish_work: usize,
    #[cfg(test)]
    poll_work: usize,
}

impl<K: Eq + Hash + Clone, V: Clone> DeltaSubscribers<K, V> {
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self {
            capacity,
            next_id: 0,
            queues: HashMap::new(),
            #[cfg(test)]
            publish_work: 0,
            #[cfg(test)]
            poll_work: 0,
        }
    }

    pub fn subscribe(&mut self) -> SubscriberId {
        let id = SubscriberId(self.next_id);
        self.next_id += 1;
        self.queues.insert(id, HashMap::new());
        id
    }

    pub fn unsubscribe(&mut self, id: SubscriberId) {
        self.queues.remove(&id);
    }

    /// Each value is a complete update for this key, so the latest value wins.
    pub fn publish(&mut self, key: K, value: V) {
        self.queues.retain(|_, queue| {
            #[cfg(test)]
            {
                self.publish_work += 1;
            }
            if queue.len() == self.capacity.get() && !queue.contains_key(&key) {
                return false;
            }
            queue.insert(key.clone(), value.clone());
            true
        });
    }

    pub fn poll(&mut self, id: SubscriberId) -> DeltaPoll<K, V> {
        #[cfg(test)]
        {
            self.poll_work += 1;
        }
        match self.queues.get_mut(&id) {
            None => DeltaPoll::ResyncRequired,
            Some(queue) if queue.is_empty() => DeltaPoll::Idle,
            Some(queue) => DeltaPoll::Deltas(std::mem::take(queue)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::TestRandom;
    use serde_json::{json, to_value};

    fn capacity() -> NonZeroUsize {
        NonZeroUsize::new(2).unwrap()
    }

    #[test]
    fn host_epoch_is_random_and_sequences_are_per_stream() {
        let random = TestRandom::new(9);
        let mut streams = Streams::new(&random, capacity());
        let jobs = streams.push(StreamId::Jobs, "accepted");
        assert_eq!(jobs.sequence, 1);
        assert_eq!(streams.push(StreamId::Console("a".into()), "online"), jobs);
        assert_eq!(streams.push(StreamId::Console("b".into()), "online"), jobs);
        assert_eq!(streams.push(StreamId::Jobs, "running").sequence, 2);
        let restarted = Streams::<&str>::new(&random, capacity()).cursor(&StreamId::Jobs);
        assert_eq!(restarted.sequence, 0);
        assert_ne!(restarted.epoch, jobs.epoch);
        assert_eq!(to_value(&jobs).unwrap(), json!({"epoch":jobs.epoch,"sequence":1}));
    }

    #[test]
    fn removed_stream_frees_its_history_and_keeps_numbering_if_reused() {
        let random = TestRandom::new(9);
        let mut streams = Streams::new(&random, capacity());
        let console = StreamId::Console("gone".into());
        streams.push(console.clone(), "a");
        let before = streams.push(console.clone(), "b");
        streams.remove_stream(&console);
        assert!(streams.streams.is_empty());
        assert_eq!(streams.cursor(&console), before);
        let StreamRead::Lines { lines, .. } = streams.read::<()>(&console, &before, || unreachable!()) else {
            panic!("a client at the last line before removal is up to date");
        };
        assert!(lines.is_empty());
        assert_eq!(streams.push(console.clone(), "c").sequence, 3);
        assert!(matches!(
            streams.read(&console, &Cursor { sequence: 1, ..before }, || "snapshot"),
            StreamRead::Gap { lowest_sequence: 3, .. }
        ));
    }

    #[test]
    fn cursor_overrun_returns_gap_and_snapshot_at_current_cursor() {
        let random = TestRandom::new(9);
        let mut streams = Streams::new(&random, capacity());
        let initial = streams.cursor(&StreamId::Jobs);
        let first = streams.push(StreamId::Jobs, "accepted");
        streams.push(StreamId::Jobs, "running");
        let last = streams.push(StreamId::Jobs, "succeeded");
        let gap = streams.read(&StreamId::Jobs, &initial, || "current state");
        assert_eq!(
            to_value(gap).unwrap(),
            json!({"kind":"gap","cursor":last,"lowestSequence":2,"snapshot":"current state"})
        );
        let StreamRead::Lines { cursor, lines } = streams.read::<()>(&StreamId::Jobs, &first, || unreachable!()) else {
            panic!("sequence immediately before history should resume");
        };
        assert_eq!(cursor, last);
        assert_eq!(lines.iter().map(|line| line.value).collect::<Vec<_>>(), ["running", "succeeded"]);
        assert_eq!(
            streams.read::<()>(&StreamId::Jobs, &last, || unreachable!()),
            StreamRead::Lines {
                cursor: last,
                lines: vec![]
            }
        );
    }

    #[test]
    fn old_epoch_returns_gap_even_for_an_empty_stream() {
        let random = TestRandom::new(9);
        let old = Streams::<&str>::new(&random, capacity()).cursor(&StreamId::Notices);
        let restarted = Streams::<&str>::new(&random, capacity());
        assert_eq!(
            restarted.read(&StreamId::Notices, &old, || "empty"),
            StreamRead::Gap {
                cursor: restarted.cursor(&StreamId::Notices),
                lowest_sequence: 1,
                snapshot: "empty"
            }
        );
    }

    #[test]
    fn repeated_delta_keys_coalesce_to_latest_value_even_at_capacity() {
        let mut deltas = DeltaSubscribers::new(capacity());
        let id = deltas.subscribe();
        deltas.publish("a", "first");
        deltas.publish("b", "other");
        deltas.publish("a", "latest");
        assert_eq!(deltas.poll(id), DeltaPoll::Deltas(HashMap::from([("a", "latest"), ("b", "other")])));
        assert_eq!(deltas.poll(id), DeltaPoll::Idle);
    }

    #[test]
    fn a_full_subscriber_is_dropped_and_fast_subscribers_keep_receiving() {
        let mut deltas = DeltaSubscribers::new(capacity());
        let slow = deltas.subscribe();
        let fast = deltas.subscribe();
        for key in ["a", "b", "c", "d"] {
            deltas.publish(key, 1);
            assert_eq!(deltas.poll(fast), DeltaPoll::Deltas(HashMap::from([(key, 1)])));
        }
        assert_eq!(deltas.poll(slow), DeltaPoll::ResyncRequired);
        assert_eq!(deltas.publish_work, 7);
        let resumed = deltas.subscribe();
        assert_ne!(resumed, slow);
        assert_eq!(deltas.poll(resumed), DeltaPoll::Idle);
    }

    #[test]
    fn idle_does_no_publish_work_and_poll_visits_one_queue() {
        let mut deltas = DeltaSubscribers::<&str, i32>::new(capacity());
        let idle = deltas.subscribe();
        for _ in 0..128 {
            deltas.subscribe();
        }
        assert_eq!(deltas.publish_work, 0);
        assert_eq!(deltas.poll_work, 0);
        assert_eq!(deltas.poll(idle), DeltaPoll::Idle);
        assert_eq!(deltas.poll_work, 1);
        assert_eq!(deltas.publish_work, 0);
    }
}
