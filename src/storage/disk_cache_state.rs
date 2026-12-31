use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

pub type ObjectKey = (String, String);

const SHARD_COUNT: usize = 64;
const BATCH_INTERVAL_MS: u64 = 1;
const BATCH_MAX_OPS: usize = 256;

fn shard_index(key: &ObjectKey) -> usize {
    let mut h: u64 = 0;
    for b in key.0.bytes().chain(key.1.bytes()) {
        h = h.wrapping_mul(31).wrapping_add(u64::from(b));
    }
    (h as usize) % SHARD_COUNT
}

struct Entry {
    size: u64,
    dirty: bool,
    /// Global access sequence; lets eviction compare recency across shards.
    used: u64,
    prev_clean: Option<ObjectKey>,
    next_clean: Option<ObjectKey>,
}

impl Entry {
    fn new(size: u64, dirty: bool) -> Self {
        Self {
            size,
            dirty,
            used: 0,
            prev_clean: None,
            next_clean: None,
        }
    }
}

struct Shard {
    clock: Arc<AtomicU64>,
    entries: HashMap<ObjectKey, Entry>,
    clean_head: Option<ObjectKey>,
    clean_tail: Option<ObjectKey>,
}

impl Shard {
    fn unlink_clean(&mut self, key: &ObjectKey) {
        let Some(entry) = self.entries.get(key) else {
            return;
        };
        if entry.prev_clean.is_none()
            && entry.next_clean.is_none()
            && self.clean_head.as_ref() != Some(key)
            && self.clean_tail.as_ref() != Some(key)
        {
            return;
        }
        let (prev, next) = (entry.prev_clean.clone(), entry.next_clean.clone());
        match prev {
            Some(ref p) => {
                if let Some(e) = self.entries.get_mut(p) {
                    e.next_clean = next.clone();
                }
            }
            None => self.clean_head = next.clone(),
        }
        match next {
            Some(ref n) => {
                if let Some(e) = self.entries.get_mut(n) {
                    e.prev_clean = prev;
                }
            }
            None => self.clean_tail = prev,
        }
        if let Some(e) = self.entries.get_mut(key) {
            e.prev_clean = None;
            e.next_clean = None;
        }
    }

    /// Links a never-read entry at the cold end so it is the first eviction candidate.
    /// A later hit promotes it to the head like any other entry.
    fn link_clean_tail(&mut self, key: &ObjectKey) {
        self.unlink_clean(key);
        let Some(entry) = self.entries.get_mut(key) else {
            return;
        };
        entry.used = 0;
        entry.prev_clean = self.clean_tail.clone();
        entry.next_clean = None;
        match self.clean_tail.replace(key.clone()) {
            Some(tail) => {
                if let Some(e) = self.entries.get_mut(&tail) {
                    e.next_clean = Some(key.clone());
                }
            }
            None => self.clean_head = Some(key.clone()),
        }
    }

    /// Recency of the least recently used clean entry, if any.
    fn clean_tail_used(&self) -> Option<u64> {
        let tail = self.clean_tail.as_ref()?;
        self.entries.get(tail).map(|entry| entry.used)
    }

    /// Bytes of clean entries last used before `clock`, counted from the least recently used one
    /// until `needed` is reached.
    fn clean_bytes_used_before(&self, clock: u64, needed: u64) -> u64 {
        let mut found = 0;
        let mut next = self.clean_tail.as_ref();
        while found < needed
            && let Some(entry) = next.and_then(|key| self.entries.get(key))
            && entry.used < clock
        {
            found += entry.size;
            next = entry.prev_clean.as_ref();
        }
        found
    }

    fn link_clean_head(&mut self, key: &ObjectKey) {
        let key = key.clone();
        let used = self.clock.fetch_add(1, Ordering::Relaxed);
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.used = used;
        }
        if self.clean_head.as_ref() == Some(&key) {
            return;
        }
        self.unlink_clean(&key);
        let old_head = self.clean_head.replace(key.clone());
        match &old_head {
            Some(head) => {
                if let Some(e) = self.entries.get_mut(head) {
                    e.prev_clean = Some(key.clone());
                }
            }
            None => self.clean_tail = Some(key.clone()),
        }
        if let Some(e) = self.entries.get_mut(&key) {
            e.prev_clean = None;
            e.next_clean = old_head;
        }
    }

    fn mark_dirty(&mut self, key: ObjectKey, size: u64) -> (i64, i64) {
        let mut dirty_delta = 0i64;
        let was_dirty = self.entries.get(&key).is_some_and(|entry| entry.dirty);
        if !was_dirty {
            self.unlink_clean(&key);
        }
        let size_delta = if let Some(entry) = self.entries.get_mut(&key) {
            let delta = size as i64 - entry.size as i64;
            entry.size = size;
            if !entry.dirty {
                entry.dirty = true;
                dirty_delta = 1;
            }
            delta
        } else {
            self.entries.insert(key, Entry::new(size, true));
            dirty_delta = 1;
            size as i64
        };
        (size_delta, dirty_delta)
    }

    fn mark_clean(&mut self, key: &ObjectKey, size: u64) -> (i64, i64) {
        let mut dirty_delta = 0i64;
        let size_delta = if let Some(entry) = self.entries.get_mut(key) {
            let delta = size as i64 - entry.size as i64;
            entry.size = size;
            if entry.dirty {
                entry.dirty = false;
                dirty_delta = -1;
            }
            // `used` is only set by reads, so a flushed write nobody read stays cold.
            if entry.used == 0 {
                self.link_clean_tail(key);
            } else {
                self.link_clean_head(key);
            }
            delta
        } else {
            let key = key.clone();
            self.entries.insert(key.clone(), Entry::new(size, false));
            self.link_clean_head(&key);
            size as i64
        };
        (size_delta, dirty_delta)
    }

    fn record_hit(&mut self, key: ObjectKey, size: u64) -> i64 {
        if let Some(entry) = self.entries.get_mut(&key) {
            let delta = size as i64 - entry.size as i64;
            entry.size = size;
            if entry.dirty {
                entry.used = self.clock.fetch_add(1, Ordering::Relaxed);
            } else {
                self.link_clean_head(&key);
            }
            return delta;
        }
        self.entries.insert(key.clone(), Entry::new(size, false));
        self.link_clean_head(&key);
        size as i64
    }

    fn remove(&mut self, key: &ObjectKey) -> Option<(u64, bool)> {
        // Unlink first: `unlink_clean` reads the entry's neighbours from the map.
        if !self.entries.get(key)?.dirty {
            self.unlink_clean(key);
        }
        let entry = self.entries.remove(key)?;
        Some((entry.size, entry.dirty))
    }

    fn pop_clean_lru(&mut self) -> Option<(ObjectKey, u64)> {
        let key = self.clean_tail.clone()?;
        let size = self.entries.get(&key)?.size;
        self.unlink_clean(&key);
        self.entries.remove(&key)?;
        Some((key, size))
    }

    fn insert_indexed(&mut self, key: ObjectKey, size: u64, dirty: bool) {
        if self.entries.contains_key(&key) {
            return;
        }
        self.entries.insert(key.clone(), Entry::new(size, dirty));
        if !dirty {
            self.link_clean_head(&key);
        }
    }

    fn rebuild_clean_lru(&mut self) {
        self.clean_head = None;
        self.clean_tail = None;
        for entry in self.entries.values_mut() {
            entry.prev_clean = None;
            entry.next_clean = None;
        }
        let keys: Vec<ObjectKey> = self
            .entries
            .iter()
            .filter(|(_, entry)| !entry.dirty)
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            self.link_clean_head(&key);
        }
    }

    fn retain_bucket(&mut self, bucket: &str) -> (i64, i64, i64) {
        let keys: Vec<ObjectKey> = self
            .entries
            .keys()
            .filter(|(b, _)| b == bucket)
            .cloned()
            .collect();
        let mut size_delta = 0i64;
        let mut entry_count_delta = 0i64;
        let mut dirty_delta = 0i64;
        for key in keys {
            if let Some((size, dirty)) = self.remove(&key) {
                size_delta -= size as i64;
                entry_count_delta -= 1;
                if dirty {
                    dirty_delta -= 1;
                }
            }
        }
        (size_delta, entry_count_delta, dirty_delta)
    }
}

pub struct DiskCacheState {
    shards: Vec<Mutex<Shard>>,
    /// Global access clock shared with the shards; each use takes the next value.
    clock: Arc<AtomicU64>,
    total_size: AtomicU64,
    entry_count: AtomicUsize,
    dirty_count: AtomicUsize,
    dirty_bytes: AtomicU64,
}

impl DiskCacheState {
    pub fn new() -> Self {
        // Starts at 1: `used == 0` marks entries that were written but never read.
        let clock = Arc::new(AtomicU64::new(1));
        let shards = (0..SHARD_COUNT)
            .map(|_| {
                Mutex::new(Shard {
                    clock: Arc::clone(&clock),
                    entries: HashMap::new(),
                    clean_head: None,
                    clean_tail: None,
                })
            })
            .collect();
        Self {
            shards,
            clock,
            total_size: AtomicU64::new(0),
            entry_count: AtomicUsize::new(0),
            dirty_count: AtomicUsize::new(0),
            dirty_bytes: AtomicU64::new(0),
        }
    }

    fn apply_shard_deltas(
        &self,
        size_delta: i64,
        entry_count_delta: i64,
        dirty_delta: i64,
        dirty_bytes_delta: i64,
    ) {
        // Negative deltas wrap to the same result as a subtraction.
        self.total_size
            .fetch_add(size_delta as u64, Ordering::Relaxed);
        self.entry_count
            .fetch_add(entry_count_delta as usize, Ordering::Relaxed);
        self.dirty_count
            .fetch_add(dirty_delta as usize, Ordering::Relaxed);
        self.dirty_bytes
            .fetch_add(dirty_bytes_delta as u64, Ordering::Relaxed);
    }

    pub fn total_size(&self) -> u64 {
        self.total_size.load(Ordering::Relaxed)
    }

    pub fn entry_count(&self) -> usize {
        self.entry_count.load(Ordering::Relaxed)
    }

    pub fn dirty_count(&self) -> usize {
        self.dirty_count.load(Ordering::Relaxed)
    }

    pub fn dirty_bytes(&self) -> u64 {
        self.dirty_bytes.load(Ordering::Relaxed)
    }

    pub fn mark_dirty_sync(&self, bucket: &str, key: &str, size: u64) {
        let key = (bucket.to_string(), key.to_string());
        let mut shard = self.shards[shard_index(&key)].lock().unwrap();
        let old = shard
            .entries
            .get(&key)
            .map(|entry| (entry.size, entry.dirty));
        let is_new = old.is_none();
        let (size_delta, dirty_delta) = shard.mark_dirty(key, size);
        drop(shard);
        let old_dirty_bytes = old
            .and_then(|(old_size, was_dirty)| was_dirty.then_some(old_size))
            .unwrap_or(0);
        let dirty_bytes_delta = size as i64 - old_dirty_bytes as i64;
        self.apply_shard_deltas(
            size_delta,
            if is_new { 1 } else { 0 },
            dirty_delta,
            dirty_bytes_delta,
        );
    }

    pub fn mark_clean_sync(&self, bucket: &str, key: &str, size: u64) {
        let key = (bucket.to_string(), key.to_string());
        let mut shard = self.shards[shard_index(&key)].lock().unwrap();
        let is_new = !shard.entries.contains_key(&key);
        let old_dirty = shard
            .entries
            .get(&key)
            .and_then(|e| e.dirty.then_some(e.size));
        let (size_delta, dirty_delta) = shard.mark_clean(&key, size);
        drop(shard);
        let dirty_bytes_delta = old_dirty.map(|s| -(s as i64)).unwrap_or(0);
        self.apply_shard_deltas(
            size_delta,
            if is_new { 1 } else { 0 },
            dirty_delta,
            dirty_bytes_delta,
        );
    }

    pub fn is_dirty_sync(&self, bucket: &str, key: &str) -> bool {
        let key = (bucket.to_string(), key.to_string());
        self.shards[shard_index(&key)]
            .lock()
            .unwrap()
            .entries
            .get(&key)
            .is_some_and(|entry| entry.dirty)
    }

    pub fn record_hit_sync(&self, bucket: &str, key: &str, size: u64) {
        let key = (bucket.to_string(), key.to_string());
        let mut shard = self.shards[shard_index(&key)].lock().unwrap();
        let is_new = !shard.entries.contains_key(&key);
        // A dirty entry's size is counted in dirty_bytes, so a resize moves that total too.
        let dirty_bytes_delta = match shard.entries.get(&key) {
            Some(entry) if entry.dirty => size as i64 - entry.size as i64,
            _ => 0,
        };
        let size_delta = shard.record_hit(key, size);
        drop(shard);
        self.apply_shard_deltas(size_delta, if is_new { 1 } else { 0 }, 0, dirty_bytes_delta);
    }

    /// Marks an existing entry dirty at its recorded size. Returns `false` when the entry is gone.
    pub fn mark_existing_dirty_sync(&self, bucket: &str, key: &str) -> bool {
        let key = (bucket.to_string(), key.to_string());
        let mut shard = self.shards[shard_index(&key)].lock().unwrap();
        let Some((size, was_dirty)) = shard.entries.get(&key).map(|e| (e.size, e.dirty)) else {
            return false;
        };
        let (size_delta, dirty_delta) = shard.mark_dirty(key, size);
        drop(shard);
        let dirty_bytes_delta = if was_dirty { 0 } else { size as i64 };
        self.apply_shard_deltas(size_delta, 0, dirty_delta, dirty_bytes_delta);
        true
    }

    /// Removes an entry unless it is dirty. The check and the removal share one shard lock, so a
    /// concurrent dirty mark cannot be lost. Returns whether the entry was removed.
    fn remove_clean_sync(&self, key: &ObjectKey) -> bool {
        let mut shard = self.shards[shard_index(key)].lock().unwrap();
        if shard.entries.get(key).is_none_or(|entry| entry.dirty) {
            return false;
        }
        let removed = shard.remove(key);
        drop(shard);
        if let Some((size, _)) = removed {
            self.apply_shard_deltas(-(size as i64), -1, 0, 0);
        }
        removed.is_some()
    }

    pub fn remove_sync(&self, bucket: &str, key: &str) -> Option<u64> {
        let key = (bucket.to_string(), key.to_string());
        let mut shard = self.shards[shard_index(&key)].lock().unwrap();
        let removed = shard.remove(&key);
        drop(shard);
        let (size, dirty) = removed?;
        self.apply_shard_deltas(
            -(size as i64),
            -1,
            if dirty { -1 } else { 0 },
            if dirty { -(size as i64) } else { 0 },
        );
        Some(size)
    }

    pub fn pop_clean_lru(&self) -> Option<(ObjectKey, u64)> {
        if let Some(victim) = self.pop_clean_lru_inner() {
            return Some(victim);
        }
        if self.entry_count.load(Ordering::Relaxed) > self.dirty_count.load(Ordering::Relaxed) {
            for shard in &self.shards {
                let mut guard = shard.lock().unwrap();
                guard.rebuild_clean_lru();
            }
            return self.pop_clean_lru_inner();
        }
        None
    }

    /// Current value of the LRU clock. An entry used after this call is stamped with a value at
    /// or above the returned one, so `has_clean_bytes_used_before` tells earlier uses from later.
    pub fn clock_now(&self) -> u64 {
        self.clock.load(Ordering::Relaxed)
    }

    /// Whether clean entries last used before LRU clock `clock` add up to at least `needed` bytes.
    /// Locks one shard at a time and stops as soon as enough bytes are found.
    pub fn has_clean_bytes_used_before(&self, clock: u64, needed: u64) -> bool {
        let mut found = 0;
        for shard in &self.shards {
            if found >= needed {
                break;
            }
            found += shard
                .lock()
                .unwrap()
                .clean_bytes_used_before(clock, needed - found);
        }
        found >= needed
    }

    /// Pops the globally least recently used clean entry: each shard keeps its own LRU list,
    /// so the victim is the oldest tail across shards.
    fn pop_clean_lru_inner(&self) -> Option<(ObjectKey, u64)> {
        loop {
            let oldest = self
                .shards
                .iter()
                .enumerate()
                .filter_map(|(index, shard)| {
                    Some((index, shard.lock().unwrap().clean_tail_used()?))
                })
                .min_by_key(|&(_, used)| used)?
                .0;
            // The shard may have changed since it was sampled; if it is now empty, resample.
            if let Some(victim) = self.shards[oldest].lock().unwrap().pop_clean_lru() {
                self.entry_count.fetch_sub(1, Ordering::Relaxed);
                self.total_size.fetch_sub(victim.1, Ordering::Relaxed);
                return Some(victim);
            }
        }
    }

    pub fn apply_bulk(&self, entries: &[(String, String, u64)], dirty: &HashSet<ObjectKey>) {
        for shard in &self.shards {
            let mut guard = shard.lock().unwrap();
            guard.entries.clear();
            guard.clean_head = None;
            guard.clean_tail = None;
        }
        let mut total_size = 0u64;
        let mut entry_count = 0usize;
        let mut dirty_count = 0usize;
        let mut dirty_bytes = 0u64;
        for (bucket, key, size) in entries {
            let object_key = (bucket.clone(), key.clone());
            let is_dirty = dirty.contains(&object_key);
            let mut shard = self.shards[shard_index(&object_key)].lock().unwrap();
            shard.insert_indexed(object_key, *size, is_dirty);
            total_size += size;
            entry_count += 1;
            if is_dirty {
                dirty_count += 1;
                dirty_bytes += size;
            }
        }
        self.total_size.store(total_size, Ordering::Relaxed);
        self.entry_count.store(entry_count, Ordering::Relaxed);
        self.dirty_count.store(dirty_count, Ordering::Relaxed);
        self.dirty_bytes.store(dirty_bytes, Ordering::Relaxed);
    }

    pub fn all_keys(&self) -> HashSet<ObjectKey> {
        let mut keys = HashSet::new();
        for shard in &self.shards {
            let guard = shard.lock().unwrap();
            keys.extend(guard.entries.keys().cloned());
        }
        keys
    }

    pub fn all_entries(&self) -> Vec<(String, String, u64)> {
        let mut out = Vec::with_capacity(self.entry_count());
        for shard in &self.shards {
            let guard = shard.lock().unwrap();
            for ((bucket, key), entry) in &guard.entries {
                out.push((bucket.clone(), key.clone(), entry.size));
            }
        }
        out
    }

    pub fn all_dirty(&self) -> HashSet<ObjectKey> {
        let mut dirty = HashSet::new();
        for shard in &self.shards {
            let guard = shard.lock().unwrap();
            for (key, entry) in &guard.entries {
                if entry.dirty {
                    dirty.insert(key.clone());
                }
            }
        }
        dirty
    }

    pub fn recalc_dirty_bytes(&self) {
        let mut bytes = 0u64;
        for shard in &self.shards {
            let guard = shard.lock().unwrap();
            for entry in guard.entries.values() {
                if entry.dirty {
                    bytes += entry.size;
                }
            }
        }
        self.dirty_bytes.store(bytes, Ordering::Relaxed);
    }

    pub fn purge_bucket_sync(&self, bucket: &str) {
        let mut size_delta = 0i64;
        let mut entry_count_delta = 0i64;
        let mut dirty_delta = 0i64;
        for shard in &self.shards {
            let mut guard = shard.lock().unwrap();
            let (s, e, d) = guard.retain_bucket(bucket);
            size_delta += s;
            entry_count_delta += e;
            dirty_delta += d;
        }
        self.apply_shard_deltas(size_delta, entry_count_delta, dirty_delta, 0);
        self.recalc_dirty_bytes();
    }

    pub fn merge_reconcile(
        &self,
        pre_scan_keys: &HashSet<ObjectKey>,
        on_disk: &HashMap<ObjectKey, u64>,
    ) -> (u64, u64) {
        let mut removed = 0u64;
        for key in pre_scan_keys {
            if on_disk.contains_key(key) {
                continue;
            }
            // A dirty entry holds the only copy of its bytes, so a missing cache file keeps it.
            if self.remove_clean_sync(key) {
                removed += 1;
            }
        }
        let mut added = 0u64;
        for (key, size) in on_disk {
            if pre_scan_keys.contains(key) || self.contains_key(key) {
                continue;
            }
            let mut shard = self.shards[shard_index(key)].lock().unwrap();
            shard.insert_indexed(key.clone(), *size, false);
            drop(shard);
            self.entry_count.fetch_add(1, Ordering::Relaxed);
            self.total_size.fetch_add(*size, Ordering::Relaxed);
            added += 1;
        }
        (removed, added)
    }

    pub fn contains_key(&self, key: &ObjectKey) -> bool {
        self.shards[shard_index(key)]
            .lock()
            .unwrap()
            .entries
            .contains_key(key)
    }

    pub fn set_dirty_set(&self, dirty: HashSet<ObjectKey>) {
        for shard in &self.shards {
            let mut guard = shard.lock().unwrap();
            for (key, entry) in &mut guard.entries {
                entry.dirty = dirty.contains(key);
            }
            guard.rebuild_clean_lru();
        }
        self.dirty_count.store(dirty.len(), Ordering::Relaxed);
        self.recalc_dirty_bytes();
    }
}

enum StateOp {
    RecordHit {
        bucket: String,
        key: String,
        size: u64,
    },
    Remove {
        bucket: String,
        key: String,
    },
    Drain(oneshot::Sender<()>),
}

#[derive(Clone)]
pub struct CacheStateHandle {
    op_tx: mpsc::UnboundedSender<StateOp>,
}

impl CacheStateHandle {
    pub fn spawn(state: Arc<DiskCacheState>) -> Self {
        let (op_tx, op_rx) = mpsc::unbounded_channel();
        let handle = Self { op_tx };
        tokio::spawn(run_state_worker(state, op_rx));
        handle
    }

    pub fn record_hit(&self, bucket: &str, key: &str, size: u64) {
        let _ = self.op_tx.send(StateOp::RecordHit {
            bucket: bucket.to_string(),
            key: key.to_string(),
            size,
        });
    }

    pub async fn remove(&self, bucket: &str, key: &str) {
        let _ = self.op_tx.send(StateOp::Remove {
            bucket: bucket.to_string(),
            key: key.to_string(),
        });
        self.drain().await;
    }

    pub async fn drain(&self) {
        let (tx, rx) = oneshot::channel();
        if self.op_tx.send(StateOp::Drain(tx)).is_err() {
            return;
        }
        let _ = rx.await;
    }
}

async fn run_state_worker(state: Arc<DiskCacheState>, mut rx: mpsc::UnboundedReceiver<StateOp>) {
    let mut pending: HashMap<ObjectKey, StateOp> = HashMap::new();
    // Armed only while `pending` is non-empty, so an idle worker never wakes.
    let mut deadline: Option<Instant> = None;

    loop {
        tokio::select! {
            msg = rx.recv() => {
                match msg {
                    Some(StateOp::Drain(done)) => {
                        apply_pending(&state, &mut pending);
                        deadline = None;
                        let _ = done.send(());
                    }
                    Some(op) => {
                        let (key, is_hit) = match &op {
                            StateOp::RecordHit { bucket, key, .. } => {
                                ((bucket.clone(), key.clone()), true)
                            }
                            StateOp::Remove { bucket, key } => ((bucket.clone(), key.clone()), false),
                            StateOp::Drain(_) => unreachable!(),
                        };
                        // The first pending op starts the batch window; later ops do not extend it.
                        if pending.is_empty() {
                            deadline = Some(Instant::now() + Duration::from_millis(BATCH_INTERVAL_MS));
                        }
                        // A hit queued after a remove must not revive the entry; the remove wins.
                        if is_hit {
                            pending.entry(key).or_insert(op);
                        } else {
                            pending.insert(key, op);
                        }
                        if pending.len() >= BATCH_MAX_OPS {
                            apply_pending(&state, &mut pending);
                            deadline = None;
                        }
                    }
                    None => {
                        apply_pending(&state, &mut pending);
                        break;
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                apply_pending(&state, &mut pending);
                deadline = None;
            }
        }
    }
}

fn apply_pending(state: &DiskCacheState, pending: &mut HashMap<ObjectKey, StateOp>) {
    for (_, op) in pending.drain() {
        match op {
            StateOp::RecordHit { bucket, key, size } => state.record_hit_sync(&bucket, &key, size),
            StateOp::Remove { bucket, key } => {
                let _ = state.remove_sync(&bucket, &key);
            }
            StateOp::Drain(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn eviction_is_globally_lru_across_shards() {
        let state = DiskCacheState::new();
        let keys: Vec<String> = (0..500).map(|i| format!("k{i}")).collect();
        for key in &keys {
            state.record_hit_sync("bucket-a", key, 1);
        }
        // Touch the oldest half so it becomes the most recent.
        for key in &keys[..250] {
            state.record_hit_sync("bucket-a", key, 1);
        }
        let evicted: Vec<String> = (0..500)
            .map(|_| state.pop_clean_lru().unwrap().0.1)
            .collect();
        let expected: Vec<String> = keys[250..].iter().chain(&keys[..250]).cloned().collect();
        assert_eq!(evicted, expected);
    }

    #[tokio::test]
    async fn state_worker_keeps_pending_remove_over_later_hit() {
        let state = Arc::new(DiskCacheState::new());
        state.mark_dirty_sync("bucket-a", "k", 10);
        let (op_tx, op_rx) = mpsc::unbounded_channel();
        op_tx
            .send(StateOp::Remove {
                bucket: "bucket-a".to_string(),
                key: "k".to_string(),
            })
            .unwrap();
        op_tx
            .send(StateOp::RecordHit {
                bucket: "bucket-a".to_string(),
                key: "k".to_string(),
                size: 10,
            })
            .unwrap();
        let (drained_tx, drained_rx) = oneshot::channel();
        op_tx.send(StateOp::Drain(drained_tx)).unwrap();

        tokio::spawn(run_state_worker(Arc::clone(&state), op_rx));
        drained_rx.await.unwrap();

        assert_eq!(state.entry_count(), 0);
    }

    /// Asserts every shard's clean list links head to tail and back, and covers each clean entry once.
    fn assert_clean_lists_valid(state: &DiskCacheState) {
        for shard in &state.shards {
            let guard = shard.lock().unwrap();
            let mut forward = Vec::new();
            let mut cursor = guard.clean_head.clone();
            while let Some(key) = cursor {
                let entry = guard
                    .entries
                    .get(&key)
                    .expect("clean list points at a removed entry");
                cursor = entry.next_clean.clone();
                forward.push(key);
            }
            let mut backward = Vec::new();
            let mut cursor = guard.clean_tail.clone();
            while let Some(key) = cursor {
                let entry = guard
                    .entries
                    .get(&key)
                    .expect("clean list points at a removed entry");
                cursor = entry.prev_clean.clone();
                backward.push(key);
            }
            backward.reverse();
            assert_eq!(forward, backward);
            let clean_count = guard.entries.values().filter(|entry| !entry.dirty).count();
            assert_eq!(forward.len(), clean_count);
        }
    }

    #[test]
    fn remove_unlinks_clean_entries_from_shard_list() {
        let state = DiskCacheState::new();
        let keys: Vec<String> = (0..300).map(|i| format!("k{i}")).collect();
        let mut shard_members: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        for key in &keys {
            let object_key = ("bucket-a".to_string(), key.clone());
            shard_members
                .entry(shard_index(&object_key))
                .or_default()
                .push(key.clone());
        }
        // Members are in insertion (oldest-first) order.
        let busy = shard_members
            .values()
            .find(|members| members.len() >= 4)
            .expect("a shard with four keys");
        let lone = &shard_members
            .values()
            .find(|members| members.len() == 1)
            .expect("a shard with one key")[0];
        for key in &keys {
            state.record_hit_sync("bucket-a", key, 1);
        }

        // Tail (oldest in shard), a middle entry, and the only entry of another shard.
        let removed = [busy[0].clone(), busy[2].clone(), lone.clone()];
        for key in &removed {
            state.remove_sync("bucket-a", key);
        }

        assert_clean_lists_valid(&state);
        let expected: Vec<String> = keys
            .iter()
            .filter(|key| !removed.contains(key))
            .cloned()
            .collect();
        let evicted: Vec<String> = (0..expected.len())
            .map(|_| state.pop_clean_lru().unwrap().0.1)
            .collect();
        assert_eq!(evicted, expected);
    }

    #[tokio::test]
    async fn queued_ops_apply_without_drain() {
        let state = Arc::new(DiskCacheState::new());
        let handle = CacheStateHandle::spawn(Arc::clone(&state));
        handle.record_hit("bucket-a", "k", 10);

        // Poll until the worker has applied the op; no drain is requested.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while state.entry_count() == 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(state.entry_count(), 1);
    }

    #[test]
    fn idle_state_worker_does_not_wake() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let state = Arc::new(DiskCacheState::new());
            let _handle = CacheStateHandle::spawn(state);
            tokio::task::yield_now().await;

            let metrics = tokio::runtime::Handle::current().metrics();
            let parks_before = metrics.worker_park_count(0);
            tokio::time::sleep(Duration::from_millis(300)).await;
            let parks = metrics.worker_park_count(0) - parks_before;
            // A 1 ms ticker would wake the worker about 300 times in this window.
            assert!(parks < 20, "idle worker parked {parks} times");
        });
    }

    #[test]
    fn flushed_write_is_evicted_before_read_entries_unless_read() {
        let state = DiskCacheState::new();
        state.record_hit_sync("bucket-a", "read-old", 1);
        for key in ["written-cold", "written-then-read"] {
            state.mark_dirty_sync("bucket-a", key, 1);
            state.mark_clean_sync("bucket-a", key, 1);
        }
        state.record_hit_sync("bucket-a", "written-then-read", 1);
        state.record_hit_sync("bucket-a", "read-new", 1);

        let evicted: Vec<String> = (0..4).map(|_| state.pop_clean_lru().unwrap().0.1).collect();
        assert_eq!(
            evicted,
            ["written-cold", "read-old", "written-then-read", "read-new"]
        );
    }
}
