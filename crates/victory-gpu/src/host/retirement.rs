//! Fence-qualified retirement across colliding recording threads.
//!
//! Shards are selected modulo 16, not owned by one thread. A producer can
//! sample a watermark, pause, then enqueue after another producer's newer
//! watermark. A FIFO prefix would strand completed objects behind that newer
//! item. Test 52 observed 306,395 inverted drain batches. Sorting all objects
//! on every inversion was the wrong scaling: group by watermark instead.
//! The tree contains submission epochs, not one node per descriptor object.

use std::collections::BTreeMap;

pub(super) struct Queue<T> {
    entries: BTreeMap<u64, Vec<T>>,
    inverted: bool,
    count: usize,
}

impl<T> Queue<T> {
    pub(super) const fn new() -> Self {
        Self { entries: BTreeMap::new(), inverted: false, count: 0 }
    }

    pub(super) fn push_back(&mut self, entry: (u64, T)) {
        if self.entries.last_key_value().is_some_and(|(&at, _)| at > entry.0) {
            self.inverted = true;
        }
        self.entries.entry(entry.0).or_default().push(entry.1);
        self.count += 1;
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize { self.count }

    /// Moves ownership out; destructors run after the shard lock is released.
    /// `finished` already includes the caller's unchanged safety lag.
    pub(super) fn drain_ready(&mut self, finished: u64, into: &mut Vec<(u64, T)>) -> bool {
        let inverted = std::mem::take(&mut self.inverted);
        while self.entries.first_key_value().is_some_and(|(&at, _)| at <= finished) {
            let Some((at, objects)) = self.entries.pop_first() else { break };
            self.count -= objects.len();
            into.extend(objects.into_iter().map(|object| (at, object)));
        }
        inverted
    }
}

#[cfg(test)]
mod tests {
    use super::Queue;
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

    #[test]
    fn repeated_inversions_are_grouped_by_epoch_without_sorting_objects() {
        let mut queue = Queue::new();
        for object in 0..10_000 { queue.push_back((object % 4, object)); }
        assert_eq!(queue.entries.len(), 4);
        assert_eq!(queue.len(), 10_000);
        let mut ready = Vec::new();
        queue.drain_ready(1, &mut ready);
        assert_eq!(ready.len(), 5000);
        assert!(ready.iter().all(|&(epoch, object)| epoch == object % 4 && epoch <= 1));
        assert_eq!(queue.entries.len(), 2);
        assert_eq!(queue.len(), 5000);
        queue.drain_ready(3, &mut ready);
        ready.sort_unstable_by_key(|entry| entry.1);
        assert!(ready.iter().enumerate().all(|(i, &(at, object))| object == i as u64 && at == object % 4));
        assert_eq!(queue.len(), 0);
    }

    #[test]
    fn delayed_producer_cannot_strand_ready_objects_behind_a_future_watermark() {
        let mut queue = Queue::new();
        queue.push_back((90, "still running"));
        queue.push_back((30, "delayed producer"));
        queue.push_back((40, "completed"));
        let mut ready = Vec::new();
        assert!(queue.drain_ready(40, &mut ready));
        assert_eq!(ready, [(30, "delayed producer"), (40, "completed")]);
        ready.clear();
        assert!(!queue.drain_ready(89, &mut ready));
        assert!(ready.is_empty());
        queue.drain_ready(90, &mut ready);
        assert_eq!(ready, [(90, "still running")]);
    }

    #[test]
    fn draining_does_not_destroy_objects_under_the_queue_lock() {
        struct Count(Arc<AtomicUsize>);
        impl Drop for Count {
            fn drop(&mut self) { self.0.fetch_add(1, Ordering::Relaxed); }
        }
        let drops = Arc::new(AtomicUsize::new(0));
        let mut queue = Queue::new();
        for at in [8, 2, 5, 2] { queue.push_back((at, Count(drops.clone()))); }
        let mut ready = Vec::new();
        queue.drain_ready(5, &mut ready);
        assert_eq!(ready.len(), 3);
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        drop(ready);
        assert_eq!(drops.load(Ordering::Relaxed), 3);
        drop(queue);
        assert_eq!(drops.load(Ordering::Relaxed), 4);
    }
}
