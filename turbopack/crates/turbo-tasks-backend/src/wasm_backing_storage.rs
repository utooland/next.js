//! In-memory snapshot-backed `TurboBackingStorage` for `wasm32-unknown-unknown`.
//!
//! Host code cannot open RocksDB/TurboPersistence inside the browser, so the WASM runtime stores
//! committed task snapshots in memory and exports/hydrates bincode blobs to/from OPFS.

use std::{
    collections::hash_map::Entry,
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::Result;
use parking_lot::{Mutex, RwLock};
use rustc_hash::FxHashMap;
use turbo_bincode::{turbo_bincode_decode, turbo_bincode_encode};
use turbo_tasks::TaskId;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use {
    crate::{
        backend::SpecificTaskDataCategory, backing_storage::compute_task_type_hash_from_components,
        database::db_invalidation::invalidation_reasons,
    },
    smallvec::SmallVec,
    std::{fmt::Display, sync::Arc},
    turbo_bincode::new_turbo_bincode_decoder,
    turbo_tasks::{DynTaskInputs, RawVc, macro_helpers::NativeFunction},
};

use crate::{
    backend::{
        TtlCounter,
        storage_schema::{AggregationChanges, TaskStorage},
    },
    backing_storage::{SnapshotItem, SnapshotMeta},
};

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) struct CommitStats;

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
impl std::fmt::Display for CommitStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("wasm no-op compaction")
    }
}

/// A captured snapshot was rejected. Its tasks must stay resident because the store
/// may still contain their previous values.
#[derive(Debug)]
pub(crate) struct SnapshotInvalidated;

impl std::fmt::Display for SnapshotInvalidated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cannot commit a snapshot to an invalidated WASM store")
    }
}

impl std::error::Error for SnapshotInvalidated {}

#[derive(bincode::Encode, bincode::Decode)]
struct WasmSnapshotState {
    next_free_task_id: u32,
    roots: Vec<(TaskId, TtlCounter)>,
    task_meta: FxHashMap<u32, Vec<u8>>,
    task_data: FxHashMap<u32, Vec<u8>>,
    task_cache: FxHashMap<[u8; 8], Vec<u32>>,
}

impl Default for WasmSnapshotState {
    fn default() -> Self {
        Self {
            next_free_task_id: 1,
            roots: Vec::new(),
            task_meta: FxHashMap::default(),
            task_data: FxHashMap::default(),
            task_cache: FxHashMap::default(),
        }
    }
}

// Session-dependent dev tasks can be scheduled for persistence even when
// their serialized state is identical to the hydrated entry. Compare just
// the categories in this batch, before exporting the entire store.
fn put_if_changed(
    items: &mut FxHashMap<u32, Vec<u8>>,
    id: u32,
    bytes: Box<[u8]>,
    requires_export: impl FnOnce(&[u8], &[u8]) -> bool,
) -> bool {
    let entry = items.entry(id);
    let export = match &entry {
        Entry::Occupied(existing) if existing.get().as_slice() == &*bytes => return false,
        Entry::Occupied(existing) => requires_export(existing.get(), &bytes),
        Entry::Vacant(_) => true,
    };
    // Keep the entire live index coherent for eviction, partial writes and the
    // next real export, even when the previous on-disk graph is still valid.
    entry.insert_entry(bytes.into_vec());
    export
}

struct WasmSnapshotStore {
    state: RwLock<WasmSnapshotState>,
    /// First invalidation reason recorded during this session. Once set, further snapshots and
    /// exports are suppressed so corrupt state cannot be persisted back to OPFS.
    invalidation_reason: Mutex<Option<String>>,
    /// Tracks mutations applied via `save_snapshot` that have not yet been exported by
    /// `export_bytes`. Updated under `state`'s write lock and cleared under `state`'s read lock so
    /// concurrent writes and exports cannot lose dirty tracking.
    dirty_since_export: AtomicBool,
}

impl WasmSnapshotStore {
    fn new(state: WasmSnapshotState) -> Self {
        Self {
            state: RwLock::new(state),
            invalidation_reason: Mutex::new(None),
            dirty_since_export: AtomicBool::new(false),
        }
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let state: WasmSnapshotState = turbo_bincode_decode(bytes)
            .map_err(|e| anyhow::anyhow!("Failed to decode WASM snapshot state: {e:?}"))?;
        Ok(Self::new(state))
    }

    fn invalidate(&self, reason_code: &str) {
        let mut reason = self.invalidation_reason.lock();
        if reason.is_none() {
            *reason = Some(reason_code.to_owned());
        }
    }

    fn invalidation_reason(&self) -> Option<String> {
        self.invalidation_reason.lock().clone()
    }

    fn ensure_valid_for_save(&self) -> Result<()> {
        if self.invalidation_reason.lock().is_some() {
            return Err(SnapshotInvalidated.into());
        }
        Ok(())
    }

    fn has_unexported_changes(&self) -> bool {
        self.dirty_since_export.load(Ordering::Acquire)
    }

    fn export_bytes(&self) -> Result<Option<Vec<u8>>> {
        self.export_bytes_inner(|| {})
    }

    fn export_bytes_inner(&self, before_commit: impl FnOnce()) -> Result<Option<Vec<u8>>> {
        if self.invalidation_reason().is_some() {
            return Ok(None);
        }
        let guard = self.state.read();
        let buffer = turbo_bincode_encode(&*guard)
            .map_err(|e| anyhow::anyhow!("Failed to encode WASM snapshot state: {e:?}"))?;
        before_commit();
        // Recheck invalidation under its mutex before clearing `dirty_since_export` and returning
        // bytes so a concurrent `invalidate()` cannot lose the dirty flag or leak invalid state.
        let reason = self.invalidation_reason.lock();
        if reason.is_some() {
            return Ok(None);
        }
        // Clear while still holding both the state read lock and the invalidation mutex so no
        // `save_snapshot` write lock or `invalidate()` can interleave.
        self.dirty_since_export.store(false, Ordering::Release);
        drop(reason);
        Ok(Some(buffer))
    }

    fn save_snapshot<I>(
        &self,
        roots: Option<Vec<(TaskId, TtlCounter)>>,
        snapshots: Vec<I>,
    ) -> Result<(SnapshotMeta, bool)>
    where
        I: IntoIterator<Item = SnapshotItem> + Send + Sync,
    {
        self.ensure_valid_for_save()?;
        let mut state = self.state.write();
        // A reader may have invalidated the store while we waited for the write lock.
        self.ensure_valid_for_save()?;

        let mut data_items = 0usize;
        let mut meta_items = 0usize;
        let mut task_cache_items = 0usize;
        let mut max_new_task_id = 0u32;
        let mut mutated = false;
        let mut aggregation = AggregationChanges::default();

        for shard in snapshots {
            for item in shard {
                match item {
                    SnapshotItem::Put {
                        task_id,
                        meta,
                        data,
                        task_type_hash,
                        ..
                    } => {
                        let id = *task_id;
                        if let Some(meta) = meta
                            && put_if_changed(&mut state.task_meta, id, meta, |old, new| {
                                mutated || aggregation.requires_export(task_id, old, new)
                            })
                        {
                            meta_items += 1;
                            mutated = true;
                        }
                        if let Some(data) = data
                            && put_if_changed(&mut state.task_data, id, data, |_, _| true)
                        {
                            data_items += 1;
                            mutated = true;
                        }
                        if let Some(task_type_hash) = task_type_hash {
                            let bucket = state.task_cache.entry(task_type_hash).or_default();
                            if !bucket.contains(&id) {
                                bucket.push(id);
                                task_cache_items += 1;
                                mutated = true;
                            }
                            max_new_task_id = max_new_task_id.max(id);
                        }
                    }
                    SnapshotItem::Delete {
                        task_id,
                        task_type_hash,
                    } => {
                        let id = *task_id;
                        mutated |= state.task_meta.remove(&id).is_some();
                        mutated |= state.task_data.remove(&id).is_some();
                        if let Some(bucket) = state.task_cache.get_mut(&task_type_hash) {
                            let before = bucket.len();
                            bucket.retain(|entry_id| *entry_id != id);
                            if bucket.len() != before {
                                mutated = true;
                            }
                            if bucket.is_empty() {
                                state.task_cache.remove(&task_type_hash);
                            }
                        }
                    }
                }
            }
        }

        let next_free = state
            .next_free_task_id
            .max(max_new_task_id.saturating_add(1));
        if next_free != state.next_free_task_id {
            state.next_free_task_id = next_free;
            mutated = true;
        }
        if let Some(roots) = roots
            && state.roots != roots
        {
            state.roots = roots;
            mutated = true;
        }

        mutated |= aggregation.has_unpaired_changes();
        if mutated {
            self.dirty_since_export.store(true, Ordering::Release);
        }

        Ok((
            SnapshotMeta {
                data_items,
                meta_items,
                task_cache_items,
                bytes_written: 0,
                bytes_deleted: 0,
                max_next_task_id: state.next_free_task_id,
            },
            mutated,
        ))
    }
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub struct TurboBackingStorage {
    inner: Option<Arc<WasmSnapshotStore>>,
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
impl TurboBackingStorage {
    /// Records an unreadable invalidation marker and panics with the original error.
    #[cold]
    #[track_caller]
    pub(crate) fn panic_on_read_error(&self, description: impl Display, error: anyhow::Error) -> ! {
        let _ = self.invalidate(invalidation_reasons::UNREADABLE);
        panic!("{description}: {error:?}");
    }

    pub(crate) fn new_in_memory() -> Self {
        Self { inner: None }
    }

    pub(crate) fn new_wasm_persistent() -> Self {
        Self {
            inner: Some(Arc::new(WasmSnapshotStore::new(
                WasmSnapshotState::default(),
            ))),
        }
    }

    pub(crate) fn from_wasm_snapshot_bytes(bytes: &[u8]) -> Result<Self> {
        Ok(Self {
            inner: Some(Arc::new(WasmSnapshotStore::from_bytes(bytes)?)),
        })
    }

    pub(crate) fn export_snapshot_bytes(&self) -> Result<Option<Vec<u8>>> {
        let Some(store) = self.inner.as_ref() else {
            return Ok(None);
        };
        store.export_bytes()
    }

    pub(crate) fn invalidation_reason(&self) -> Option<String> {
        self.inner
            .as_ref()
            .and_then(|store| store.invalidation_reason())
    }

    pub(crate) fn has_unexported_changes(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|store| store.has_unexported_changes())
    }

    pub(crate) fn invalidate(&self, reason_code: &str) -> Result<()> {
        if let Some(store) = self.inner.as_ref() {
            store.invalidate(reason_code);
        }
        Ok(())
    }

    pub(crate) fn next_free_task_id(&self) -> Result<TaskId> {
        let Some(store) = self.inner.as_ref() else {
            return Ok(TaskId::MIN);
        };
        let next = store.state.read().next_free_task_id.max(*TaskId::MIN);
        Ok(TaskId::try_from(next)?)
    }

    pub(crate) fn roots(&self) -> Result<Vec<(TaskId, TtlCounter)>> {
        let Some(store) = self.inner.as_ref() else {
            return Ok(Vec::new());
        };
        Ok(store.state.read().roots.clone())
    }

    pub(crate) fn save_snapshot<I>(
        &self,
        roots: Option<Vec<(TaskId, TtlCounter)>>,
        snapshots: Vec<I>,
    ) -> Result<(SnapshotMeta, bool)>
    where
        I: IntoIterator<Item = SnapshotItem> + Send + Sync,
    {
        let Some(store) = self.inner.as_ref() else {
            return Ok((SnapshotMeta::default(), false));
        };
        store.save_snapshot(roots, snapshots)
    }

    pub(crate) fn lookup_task_candidates(
        &self,
        native_fn: &'static NativeFunction,
        this: Option<RawVc>,
        arg: &dyn DynTaskInputs,
    ) -> Result<SmallVec<[TaskId; 1]>> {
        let Some(store) = self.inner.as_ref() else {
            return Ok(SmallVec::new());
        };
        let state = store.state.read();
        if state.task_cache.is_empty() {
            return Ok(SmallVec::new());
        }
        let hash = compute_task_type_hash_from_components(native_fn, this, arg);
        let Some(ids) = state.task_cache.get(&hash) else {
            return Ok(SmallVec::new());
        };
        let mut task_ids = SmallVec::with_capacity(ids.len());
        for &id in ids {
            task_ids.push(TaskId::try_from(id)?);
        }
        Ok(task_ids)
    }

    pub(crate) fn lookup_data(
        &self,
        task_id: TaskId,
        category: SpecificTaskDataCategory,
    ) -> Result<Option<TaskStorage>> {
        let Some(store) = self.inner.as_ref() else {
            return Ok(None);
        };
        let state = store.state.read();
        let bytes = match category {
            SpecificTaskDataCategory::Meta => state.task_meta.get(&*task_id),
            SpecificTaskDataCategory::Data => state.task_data.get(&*task_id),
        };
        let Some(bytes) = bytes else {
            return Ok(None);
        };
        let mut storage = TaskStorage::default();
        let mut decoder = new_turbo_bincode_decoder(bytes.as_slice());
        storage
            .decode(category, &mut decoder)
            .map_err(|e| anyhow::anyhow!("Failed to decode {category:?} for {task_id}: {e:?}"))?;
        Ok(Some(storage))
    }

    pub(crate) fn batch_lookup_data(
        &self,
        task_ids: &[TaskId],
        category: SpecificTaskDataCategory,
        on_result: impl Fn(usize, Option<TaskStorage>) -> Result<()> + Sync,
    ) -> Result<()> {
        let Some(store) = self.inner.as_ref() else {
            for index in 0..task_ids.len() {
                on_result(index, None)?;
            }
            return Ok(());
        };
        let state = store.state.read();
        let map = match category {
            SpecificTaskDataCategory::Meta => &state.task_meta,
            SpecificTaskDataCategory::Data => &state.task_data,
        };
        for (index, &task_id) in task_ids.iter().enumerate() {
            let Some(bytes) = map.get(&*task_id) else {
                on_result(index, None)?;
                continue;
            };
            let mut storage = TaskStorage::new();
            let mut decoder = new_turbo_bincode_decoder(bytes.as_slice());
            storage.decode(category, &mut decoder).map_err(|e| {
                anyhow::anyhow!("Failed to decode {category:?} for {task_id}: {e:?}")
            })?;
            on_result(index, Some(storage))?;
        }
        Ok(())
    }

    pub(crate) fn compact(&self) -> Result<Option<CommitStats>> {
        Ok(None)
    }

    pub(crate) fn shutdown(&self) {}

    pub(crate) fn has_unrecoverable_write_error(&self) -> bool {
        self.invalidation_reason().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_put(id: u32, hash: [u8; 8], meta: Vec<u8>, data: Vec<u8>) -> SnapshotItem {
        SnapshotItem::Put {
            task_id: TaskId::try_from(id).unwrap(),
            meta: Some(meta.into_boxed_slice()),
            data: Some(data.into_boxed_slice()),
            task_type_hash: Some(hash),
            #[cfg(feature = "print_cache_item_size")]
            stats: Box::default(),
        }
    }

    #[test]
    fn roundtrip_and_dirty_tracking() {
        let store = WasmSnapshotStore::new(WasmSnapshotState::default());
        assert!(!store.has_unexported_changes());

        let hash = [1u8; 8];
        let (meta, changed) = store
            .save_snapshot(
                Some(vec![(
                    TaskId::try_from(42).unwrap(),
                    TtlCounter::MostRecent,
                )]),
                vec![vec![make_put(42, hash, vec![1, 2], vec![3, 4])]],
            )
            .unwrap();
        assert!(changed);
        assert_eq!(meta.data_items, 1);
        assert_eq!(meta.meta_items, 1);
        assert_eq!(meta.task_cache_items, 1);
        assert_eq!(meta.max_next_task_id, 43);
        assert!(store.has_unexported_changes());

        let bytes = store.export_bytes().unwrap().expect("snapshot bytes");
        assert!(!store.has_unexported_changes());

        let restored = WasmSnapshotStore::from_bytes(&bytes).unwrap();
        assert!(!restored.has_unexported_changes());
        let state = restored.state.read();
        assert_eq!(state.next_free_task_id, 43);
        assert_eq!(
            state.task_meta.get(&42).map(Vec::as_slice),
            Some(&[1, 2][..])
        );
        assert_eq!(
            state.task_data.get(&42).map(Vec::as_slice),
            Some(&[3, 4][..])
        );
        assert_eq!(
            state.task_cache.get(&hash).map(Vec::as_slice),
            Some(&[42][..])
        );
        assert_eq!(state.roots.len(), 1);
    }

    #[test]
    fn identical_put_after_hydration_keeps_the_snapshot_clean() {
        let store = WasmSnapshotStore::new(WasmSnapshotState::default());
        let put = || make_put(7, [1; 8], vec![1, 2], vec![3, 4]);
        store.save_snapshot(None, vec![vec![put()]]).unwrap();
        let bytes = store.export_bytes().unwrap().unwrap();
        let restored = WasmSnapshotStore::from_bytes(&bytes).unwrap();
        let (_, changed) = restored.save_snapshot(None, vec![vec![put()]]).unwrap();
        assert!(!changed);
        assert!(!restored.has_unexported_changes());

        // A same-length edit to either category must still be exported. A
        // duplicate put before the export cannot clear a pending change.
        for (meta, data) in [(vec![2, 1], vec![3, 4]), (vec![2, 1], vec![4, 3])] {
            let edit = || make_put(7, [1; 8], meta.clone(), data.clone());
            let (_, changed) = restored.save_snapshot(None, vec![vec![edit()]]).unwrap();
            assert!(changed);
            assert!(restored.has_unexported_changes());
            let (_, changed) = restored.save_snapshot(None, vec![vec![edit()]]).unwrap();
            assert!(!changed);
            assert!(restored.has_unexported_changes());
            restored.export_bytes().unwrap().unwrap();
            assert!(!restored.has_unexported_changes());
            restored.save_snapshot(None, vec![vec![edit()]]).unwrap();
            assert!(!restored.has_unexported_changes());
        }
    }

    #[test]
    fn rebalancing_on_reload_updates_the_live_index_without_forcing_an_export() {
        let meta = TaskStorage::test_aggregation_meta;
        let leaf = meta(16, &[(1, 1), (2, 1)], &[]);
        let parent = meta(18, &[(1, 1)], &[]);
        let raised = meta(19, &[(1, 2)], &[]);
        let follower = meta(18, &[(1, 1)], &[(3, 1)]);
        let pair = |leaf: &[u8], parent: &[u8], data: u8| {
            vec![
                vec![make_put(2, [2; 8], parent.to_vec(), vec![2])],
                vec![make_put(3, [3; 8], leaf.to_vec(), vec![data])],
            ]
        };
        let store = WasmSnapshotStore::new(WasmSnapshotState::default());
        store.save_snapshot(None, pair(&leaf, &parent, 3)).unwrap();
        let original = store.export_bytes().unwrap().unwrap();
        let restored = WasmSnapshotStore::from_bytes(&original).unwrap();
        let (_, changed) = restored
            .save_snapshot(None, pair(&raised, &follower, 3))
            .unwrap();
        assert!(!changed);
        assert!(!restored.has_unexported_changes());
        assert_eq!(restored.state.read().task_meta[&2], follower);
        assert_eq!(restored.state.read().task_meta[&3], raised);

        // A later data-only write must export the whole rebalanced index.
        let mut edit = make_put(3, [3; 8], vec![], vec![4]);
        if let SnapshotItem::Put { meta, .. } = &mut edit {
            *meta = None;
        }
        assert!(restored.save_snapshot(None, vec![vec![edit]]).unwrap().1);
        let bytes = restored.export_bytes().unwrap().unwrap();
        let updated = WasmSnapshotStore::from_bytes(&bytes).unwrap();
        let state = updated.state.read();
        assert_eq!(state.task_meta[&2], follower);
        assert_eq!(state.task_meta[&3], raised);
        assert_eq!(state.task_data[&3], vec![4]);

        // A different edge (4) cannot be explained by changing the rank of 3.
        let unrelated = meta(18, &[(1, 1)], &[(3, 1), (4, 1)]);
        for items in [
            pair(&leaf, &follower, 3),
            pair(&raised, &unrelated, 3),
            pair(&raised, &follower, 4),
        ] {
            let restored = WasmSnapshotStore::from_bytes(&original).unwrap();
            assert!(restored.save_snapshot(None, items).unwrap().1);
            assert!(restored.has_unexported_changes());
        }

        // A separate rebalanced pair must not mask a rank-only change on 4.
        let isolated = |rank| make_put(4, [4; 8], meta(rank, &[], &[]), vec![4]);
        let restored = WasmSnapshotStore::from_bytes(&original).unwrap();
        restored
            .save_snapshot(None, vec![vec![isolated(20)]])
            .unwrap();
        restored.export_bytes().unwrap().unwrap();
        let mut items = pair(&raised, &follower, 3);
        items.push(vec![isolated(21)]);
        assert!(restored.save_snapshot(None, items).unwrap().1);
        assert!(restored.has_unexported_changes());
    }

    #[test]
    fn root_only_updates_remain_observable() {
        let store = WasmSnapshotStore::new(WasmSnapshotState::default());
        let save = |roots| {
            store
                .save_snapshot(Some(roots), Vec::<Vec<SnapshotItem>>::new())
                .unwrap()
                .1
        };
        let root = (TaskId::try_from(9).unwrap(), TtlCounter::MostRecent);
        assert!(save(vec![root]));
        store.export_bytes().unwrap().unwrap();
        assert!(!save(vec![root]));
        assert!(!store.has_unexported_changes());
        assert!(save(vec![]));
        assert!(store.has_unexported_changes());
    }

    #[test]
    fn delete_removes_entries_and_empty_bucket() {
        let store = WasmSnapshotStore::new(WasmSnapshotState::default());
        let hash = [7u8; 8];
        store
            .save_snapshot(None, vec![vec![make_put(10, hash, vec![9], vec![8])]])
            .unwrap();
        let _ = store.export_bytes().unwrap();
        assert!(!store.has_unexported_changes());

        let (_, changed) = store
            .save_snapshot(
                None,
                vec![vec![SnapshotItem::Delete {
                    task_id: TaskId::try_from(10).unwrap(),
                    task_type_hash: hash,
                }]],
            )
            .unwrap();
        assert!(changed);
        assert!(store.has_unexported_changes());
        let state = store.state.read();
        assert!(!state.task_meta.contains_key(&10));
        assert!(!state.task_data.contains_key(&10));
        assert!(!state.task_cache.contains_key(&hash));
    }

    #[test]
    fn invalidation_preserves_first_reason_and_blocks_export() {
        let store = WasmSnapshotStore::new(WasmSnapshotState::default());
        store.invalidate("FIRST");
        store.invalidate("SECOND");
        assert_eq!(store.invalidation_reason().as_deref(), Some("FIRST"));
        assert!(store.export_bytes().unwrap().is_none());

        let result = store.save_snapshot(None, vec![vec![make_put(5, [2u8; 8], vec![1], vec![2])]]);
        assert!(result.unwrap_err().is::<SnapshotInvalidated>());
        assert!(!store.has_unexported_changes());
        assert!(store.state.read().task_data.is_empty());
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn invalidation_while_waiting_for_write_lock_rejects_snapshot() {
        use std::{
            thread,
            time::{Duration, Instant},
        };

        let store = WasmSnapshotStore::new(WasmSnapshotState::default());
        thread::scope(|scope| {
            // A reader can discover corrupt data after the writer's first check.
            let reader = store.state.read();
            let writer = scope.spawn(|| {
                store.save_snapshot(None, vec![vec![make_put(5, [2; 8], vec![1], vec![2])]])
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while !store.state.is_locked_exclusive() {
                assert!(Instant::now() < deadline, "writer never requested the lock");
                thread::yield_now();
            }
            store.invalidate("UNREADABLE");
            drop(reader);
            let err = writer.join().unwrap().unwrap_err();
            assert!(err.is::<SnapshotInvalidated>());
        });
        assert!(store.state.read().task_data.is_empty());
        assert!(!store.has_unexported_changes());
    }

    #[test]
    fn noop_save_does_not_mark_dirty() {
        let store = WasmSnapshotStore::new(WasmSnapshotState::default());
        store
            .save_snapshot(None, Vec::<Vec<SnapshotItem>>::new())
            .unwrap();
        assert!(!store.has_unexported_changes());
    }

    #[test]
    fn from_bytes_rejects_corrupt_bincode() {
        let err = match WasmSnapshotStore::from_bytes(b"not-valid-bincode") {
            Ok(_) => panic!("corrupt bincode must fail to decode"),
            Err(err) => err,
        };
        assert!(
            err.to_string()
                .contains("Failed to decode WASM snapshot state")
        );
    }

    #[test]
    fn unreadable_invalidation_blocks_further_snapshots() {
        let store = WasmSnapshotStore::new(WasmSnapshotState::default());
        store.invalidate(crate::database::db_invalidation::invalidation_reasons::UNREADABLE);
        assert_eq!(
            store.invalidation_reason().as_deref(),
            Some(crate::database::db_invalidation::invalidation_reasons::UNREADABLE)
        );
        assert!(store.export_bytes().unwrap().is_none());
        let err = store
            .save_snapshot(None, vec![vec![make_put(9, [3u8; 8], vec![1], vec![2])]])
            .unwrap_err();
        assert!(err.is::<SnapshotInvalidated>());
        assert!(!store.has_unexported_changes());
    }

    #[test]
    fn invalidation_during_export_returns_none_and_preserves_dirty_flag() {
        let store = WasmSnapshotStore::new(WasmSnapshotState::default());
        store
            .save_snapshot(None, vec![vec![make_put(11, [4u8; 8], vec![1], vec![2])]])
            .unwrap();
        assert!(store.has_unexported_changes());

        let exported = store
            .export_bytes_inner(|| {
                store
                    .invalidate(crate::database::db_invalidation::invalidation_reasons::UNREADABLE);
            })
            .unwrap();

        assert!(exported.is_none());
        assert_eq!(
            store.invalidation_reason().as_deref(),
            Some(crate::database::db_invalidation::invalidation_reasons::UNREADABLE)
        );
        assert!(store.has_unexported_changes());
    }
}
