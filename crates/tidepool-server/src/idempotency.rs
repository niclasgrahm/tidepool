//! `Idempotency-Key`: a retried write with the same key gets the first
//! response again and writes nothing.
//!
//! Keys are per credential and table (plan §9.2), so one producer can
//! neither claim nor evict another's, and remembered for a day, at most
//! [`CAPACITY`] per credential. Retries are answered from
//! this map; with a data directory the writer also logs each key with the
//! batch it came with and the response it got, and keeps live keys in
//! checkpoints (`tidepool_store::keys`), so the map is rebuilt on startup
//! ([`Keys::restore`]) and a retry of a write acknowledged just before a
//! restart still writes nothing. Without one, keys last as long as the
//! process (and so does the data). A key whose first request is still
//! running answers `409` rather than waiting, which keeps this a map and not
//! a queue.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tidepool_model::ir::TableId;
use tidepool_protocol::IngestResponse;
use tidepool_store::keys::{CAPACITY, Keyed, Scoped, TTL};

#[derive(Clone, Debug)]
enum Slot {
    InFlight,
    Done {
        at: Instant,
        /// Which finish this is: tells the queue entry made for it from one
        /// left by an earlier finish of the same key.
        serial: u64,
        response: IngestResponse,
    },
}

/// What a request with a key should do.
#[derive(Debug, PartialEq, Eq)]
pub enum Begin {
    /// First time: go ahead, then [`Keys::finish`] or [`Keys::abandon`].
    Fresh,
    /// Seen and finished: answer this.
    Done(IngestResponse),
    /// Seen and still running.
    InFlight,
}

type Id = (TableId, String);

/// One credential's keys, by table and key, and the order they finished in.
/// Expiring and evicting take from the front of that queue, so they cost the
/// same however many keys there are.
#[derive(Debug, Default)]
struct Own {
    slots: HashMap<Arc<Id>, Slot>,
    /// Finished keys, oldest first, with their slot's serial. An entry whose
    /// serial isn't its slot's any more is stale, and is skipped. A key in
    /// flight has no entry, so it is never evicted.
    finished: VecDeque<(u64, Arc<Id>)>,
    serial: u64,
    /// Queue entries looked at, for testing that eviction doesn't rescan.
    #[cfg(test)]
    looked: usize,
}

impl Own {
    /// When the slot `entry` was made for finished; `None` if it's stale.
    fn finished_at(&self, (serial, id): &(u64, Arc<Id>)) -> Option<Instant> {
        match self.slots.get(id) {
            Some(Slot::Done { at, serial: s, .. }) if s == serial => Some(*at),
            _ => None,
        }
    }

    /// Forget expired keys, then the oldest finished ones while there are
    /// [`CAPACITY`] or more.
    fn make_room(&mut self, now: Instant) {
        while let Some(entry) = self.finished.front() {
            #[cfg(test)]
            {
                self.looked += 1;
            }
            let live = self.finished_at(entry);
            if live.is_some_and(|at| now.duration_since(at) < TTL) && self.slots.len() < CAPACITY {
                break;
            }
            if let Some((_, id)) = self.finished.pop_front()
                && live.is_some()
            {
                self.slots.remove(&id);
            }
        }
    }

    fn finish(&mut self, id: Id, response: IngestResponse, at: Instant) {
        // stale entries go when they reach the front; should they ever
        // outnumber the keys before that, all go at once (which takes as
        // many finishes as it looks at entries)
        if self.finished.len() > 2 * self.slots.len() + 64 {
            let mut finished = std::mem::take(&mut self.finished);
            finished.retain(|entry| self.finished_at(entry).is_some());
            self.finished = finished;
        }
        self.serial += 1;
        let serial = self.serial;
        let id = Arc::new(id);
        self.finished.push_back((serial, Arc::clone(&id)));
        self.slots.insert(
            id,
            Slot::Done {
                at,
                serial,
                response,
            },
        );
    }
}

#[derive(Debug, Default)]
pub struct Keys(Mutex<HashMap<String, Own>>);

impl Keys {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Own>> {
        // a panic while holding this lock leaves at worst a stale queue
        // entry or a key remembered past its day, so poisoning is ignorable
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn begin(&self, table: TableId, key: &Scoped, now: Instant) -> Begin {
        let mut all = self.lock();
        let keys = all.entry(key.credential.clone()).or_default();
        let id = (table, key.key.clone());
        match keys.slots.get(&id) {
            Some(Slot::InFlight) => return Begin::InFlight,
            Some(Slot::Done { at, response, .. }) if now.duration_since(*at) < TTL => {
                return Begin::Done(response.clone());
            }
            _ => {}
        }
        keys.make_room(now);
        keys.slots.insert(Arc::new(id), Slot::InFlight);
        Begin::Fresh
    }

    pub fn finish(&self, table: TableId, key: &Scoped, response: IngestResponse, now: Instant) {
        self.lock()
            .entry(key.credential.clone())
            .or_default()
            .finish((table, key.key.clone()), response, now);
    }

    /// The request failed before writing: forget the key so a retry runs.
    pub fn abandon(&self, table: TableId, key: &Scoped) {
        if let Some(keys) = self.lock().get_mut(&key.credential) {
            keys.slots.remove(&(table, key.key.clone()));
        }
    }

    /// Remember keys the data directory held (oldest first), each as old
    /// as its record says, as of `now` (an `Instant`, and milliseconds
    /// since the Unix epoch).
    pub fn restore(&self, keyed: Vec<Keyed>, now: Instant, now_ms: u64) {
        let mut keys = self.lock();
        for k in keyed {
            let age = k.age(now_ms);
            let Some(at) = now.checked_sub(age).filter(|_| age < TTL) else {
                continue;
            };
            let response = response_of(&k);
            keys.entry(k.credential)
                .or_default()
                .finish((k.table, k.key), response, at);
        }
    }
}

/// The response a logged write was acknowledged with.
pub fn response_of(keyed: &Keyed) -> IngestResponse {
    IngestResponse {
        written: keyed.applied.written as u64,
        replaced: keyed.applied.replaced as u64,
        missing: keyed.applied.missing as u64,
        epoch: keyed.epoch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(epoch: u64) -> IngestResponse {
        IngestResponse {
            written: 1,
            replaced: 0,
            missing: 0,
            epoch,
        }
    }

    fn key(credential: &str, key: &str) -> Scoped {
        Scoped {
            credential: credential.into(),
            key: key.into(),
        }
    }

    #[test]
    fn a_finished_key_returns_the_first_response() {
        let keys = Keys::default();
        let now = Instant::now();
        let k = key("kayak", "k");
        assert_eq!(keys.begin(TableId(1), &k, now), Begin::Fresh);
        assert_eq!(keys.begin(TableId(1), &k, now), Begin::InFlight);
        keys.finish(TableId(1), &k, response(7), now);
        assert_eq!(keys.begin(TableId(1), &k, now), Begin::Done(response(7)));
        // keys are per table
        assert_eq!(keys.begin(TableId(2), &k, now), Begin::Fresh);
    }

    #[test]
    fn keys_are_per_credential() {
        let keys = Keys::default();
        let now = Instant::now();
        let kayak = key("kayak", "batch-1");
        keys.finish(TableId(1), &kayak, response(7), now);
        // another credential's same key is its own: it neither gets kayak's
        // response nor stops kayak's
        let other = key("sensors", "batch-1");
        assert_eq!(keys.begin(TableId(1), &other, now), Begin::Fresh);
        keys.finish(TableId(1), &other, response(9), now);
        assert_eq!(
            keys.begin(TableId(1), &kayak, now),
            Begin::Done(response(7))
        );
        // and a flood of fresh keys from one evicts only its own
        for i in 0..=CAPACITY {
            let flood = key("sensors", &format!("f{i}"));
            assert_eq!(keys.begin(TableId(1), &flood, now), Begin::Fresh);
            keys.finish(TableId(1), &flood, response(1), now);
        }
        assert_eq!(
            keys.begin(TableId(1), &kayak, now),
            Begin::Done(response(7))
        );
    }

    #[test]
    fn an_abandoned_key_can_run_again_and_old_keys_expire() {
        let keys = Keys::default();
        let now = Instant::now();
        let k = key("kayak", "k");
        assert_eq!(keys.begin(TableId(1), &k, now), Begin::Fresh);
        keys.abandon(TableId(1), &k);
        assert_eq!(keys.begin(TableId(1), &k, now), Begin::Fresh);
        keys.finish(TableId(1), &k, response(1), now);
        assert_eq!(keys.begin(TableId(1), &k, now + TTL), Begin::Fresh);
    }

    #[test]
    fn restored_keys_keep_their_age_and_credential() {
        let keys = Keys::default();
        let now = Instant::now() + TTL; // room to go back a day
        let now_ms = 10 * 86_400_000;
        let logged = |key: &str, hours_ago: u64| Keyed {
            credential: "kayak".into(),
            table: TableId(1),
            key: key.into(),
            at: now_ms - hours_ago * 3_600_000,
            applied: tidepool_store::Applied {
                written: 1,
                ..tidepool_store::Applied::default()
            },
            epoch: 7,
        };
        keys.restore(vec![logged("old", 25), logged("new", 23)], now, now_ms);
        assert_eq!(
            keys.begin(TableId(1), &key("kayak", "old"), now),
            Begin::Fresh
        );
        assert_eq!(
            keys.begin(TableId(1), &key("kayak", "new"), now),
            Begin::Done(response(7))
        );
        assert_eq!(
            keys.begin(TableId(1), &key("other", "new"), now),
            Begin::Fresh
        );
        // and it expires a day after it was written, not after the restart
        let later = now + std::time::Duration::from_hours(1);
        assert_eq!(
            keys.begin(TableId(1), &key("kayak", "new"), later),
            Begin::Fresh
        );
    }

    /// A credential's keys filled to capacity: `k0`, the oldest, and on.
    fn full(now: Instant) -> Keys {
        let keys = Keys::default();
        for i in 0..CAPACITY {
            keys.finish(
                TableId(1),
                &key("kayak", &format!("k{i}")),
                response(1),
                now,
            );
        }
        keys
    }

    fn known(keys: &Keys, name: &str) -> bool {
        keys.lock()
            .get("kayak")
            .is_some_and(|own| own.slots.contains_key(&(TableId(1), name.to_string())))
    }

    #[test]
    fn at_capacity_each_new_key_evicts_the_oldest_and_looks_no_further() {
        let now = Instant::now();
        let keys = full(now);
        let looked = |keys: &Keys| keys.lock().get("kayak").map_or(0, |own| own.looked);
        let before = looked(&keys);
        for i in 0..1000 {
            let k = key("kayak", &format!("new{i}"));
            assert_eq!(keys.begin(TableId(1), &k, now), Begin::Fresh);
            keys.finish(TableId(1), &k, response(1), now);
        }
        // the one it evicts and the one it stops at
        assert!(looked(&keys) - before <= 2000, "{}", looked(&keys));
        assert!(!known(&keys, "k999"));
        assert!(known(&keys, "k1000") && known(&keys, "new0"));
        let all = keys.lock();
        let own = all.get("kayak").unwrap_or_else(|| panic!("no keys"));
        assert_eq!((own.slots.len(), own.finished.len()), (CAPACITY, CAPACITY));
    }

    #[test]
    fn a_key_in_flight_is_never_evicted() {
        let now = Instant::now();
        let keys = Keys::default();
        let running = key("kayak", "running");
        assert_eq!(keys.begin(TableId(1), &running, now), Begin::Fresh);
        for i in 0..CAPACITY + 10 {
            let k = key("kayak", &format!("k{i}"));
            assert_eq!(keys.begin(TableId(1), &k, now), Begin::Fresh);
            keys.finish(TableId(1), &k, response(1), now);
        }
        assert_eq!(keys.begin(TableId(1), &running, now), Begin::InFlight);
        // a day on, when everything finished has expired, too
        assert_eq!(
            keys.begin(TableId(1), &key("kayak", "next"), now + TTL),
            Begin::Fresh
        );
        assert_eq!(keys.begin(TableId(1), &running, now + TTL), Begin::InFlight);
        assert_eq!(keys.lock().get("kayak").map(|own| own.slots.len()), Some(2));
    }

    #[test]
    fn an_entry_left_by_an_earlier_finish_never_drops_a_newer_one() {
        let now = Instant::now();
        let keys = full(now);
        // a key from the middle runs again: its first entry stays queued,
        // stale, ahead of the one its second finish adds
        let again = key("kayak", "k50");
        keys.abandon(TableId(1), &again);
        assert_eq!(keys.begin(TableId(1), &again, now), Begin::Fresh);
        keys.finish(TableId(1), &again, response(2), now);
        // evicting past the stale entry leaves the key, now the newest
        for i in 0..100 {
            let k = key("kayak", &format!("b{i}"));
            assert_eq!(keys.begin(TableId(1), &k, now), Begin::Fresh);
        }
        assert_eq!(
            keys.begin(TableId(1), &again, now),
            Begin::Done(response(2))
        );
        assert!(!known(&keys, "k51") && known(&keys, "k101"));
    }

    #[test]
    fn finishing_one_key_over_and_over_does_not_grow_the_queue() {
        let now = Instant::now();
        let keys = Keys::default();
        keys.finish(TableId(1), &key("kayak", "first"), response(1), now);
        for i in 0..10_000 {
            keys.finish(TableId(1), &key("kayak", "k"), response(i), now);
        }
        let all = keys.lock();
        let own = all.get("kayak").unwrap_or_else(|| panic!("no keys"));
        assert!(own.finished.len() < 100, "{}", own.finished.len());
        assert_eq!(own.slots.len(), 2);
    }

    #[test]
    fn restored_keys_are_evicted_before_the_ones_finished_since() {
        let now = Instant::now() + TTL;
        let now_ms = 10 * 86_400_000;
        let restored = (0..CAPACITY)
            .map(|i| Keyed {
                credential: "kayak".into(),
                table: TableId(1),
                key: format!("k{i}"),
                at: now_ms - 1000,
                applied: tidepool_store::Applied::default(),
                epoch: 7,
            })
            .collect();
        let keys = Keys::default();
        keys.restore(restored, now, now_ms);
        for name in ["a", "b"] {
            let k = key("kayak", name);
            assert_eq!(keys.begin(TableId(1), &k, now), Begin::Fresh);
            keys.finish(TableId(1), &k, response(1), now);
        }
        assert!(!known(&keys, "k0") && !known(&keys, "k1"));
        assert!(known(&keys, "k2") && known(&keys, "a") && known(&keys, "b"));
    }
}
