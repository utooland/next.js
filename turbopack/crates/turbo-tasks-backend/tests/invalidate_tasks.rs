#![feature(arbitrary_self_types)]
#![allow(clippy::needless_return)] // tokio macro-generated code doesn't respect this

mod util;

use std::sync::atomic::{AtomicU32, Ordering};

use turbo_tasks::{ResolvedVc, State, TRANSIENT_TASK_BIT, TaskId, Vc, backend::Backend};
use turbo_tasks_backend::TestSnapshotOutcome;

use crate::util::create_tt;

static EXECUTIONS: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];

#[turbo_tasks::function(operation, root)]
fn leaf(index: u32) -> Vc<u32> {
    // Tasks without an invalidator or dependencies are immutable and must not be invalidated.
    let _ = turbo_tasks::get_invalidator();
    let executions = EXECUTIONS[index as usize].fetch_add(1, Ordering::SeqCst) + 1;
    Vc::cell(executions)
}

/// `Backend::invalidate_tasks` with a batch containing ids of tasks that don't exist (persistent
/// and transient) invalidates the existing tasks once each and skips the rest.
///
/// Restoring non-resident tasks in a batch is covered by the `try_tasks_*` unit tests in
/// `backend/operation/mod.rs`; eviction here is best-effort, as tasks held by this session may
/// stay resident.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalidate_tasks_mixed_batch() {
    let (tt, _persistence_dir) = create_tt("invalidate_tasks_mixed_batch");
    let tt2 = tt.clone();

    let result = turbo_tasks::run_once(tt.clone(), async move {
        let leaves = [leaf(0), leaf(1)];
        for leaf in leaves {
            assert_eq!(*leaf.read_strongly_consistent().await?, 1);
        }

        // Persist the tasks, so the missing persistent id is looked up in a real store, and evict
        // what can be evicted.
        let TestSnapshotOutcome { had_new_data, .. } =
            tt2.backend().snapshot_and_evict_for_testing(&tt2);
        assert!(had_new_data, "snapshot should have persisted data");

        let [a, b] = leaves.map(|leaf| leaf.task_id());
        let missing_persistent = TaskId::new(0x00ff_ffff).unwrap();
        let missing_transient = TaskId::new(TRANSIENT_TASK_BIT | 0x00ff_ffff).unwrap();
        tt2.backend()
            .invalidate_tasks(&[missing_persistent, a, b, missing_transient], &tt2);

        for leaf in leaves {
            assert_eq!(
                *leaf.read_strongly_consistent().await?,
                2,
                "every existing task re-executes exactly once"
            );
        }

        anyhow::Ok(())
    })
    .await;
    tt.stop_and_wait().await;
    result.unwrap();
}

/// Reproduce the gap between the shutdown barrier and storage teardown
/// without depending on the timing of an OS filesystem notification.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ignore_late_watcher_batch() {
    let (tt, _dir) = create_tt("ignore_late_watcher_batch");
    let worker = tt.clone();
    let result = turbo_tasks::run_once(tt.clone(), async move {
        let task = leaf(2);
        assert_eq!(*task.read_strongly_consistent().await?, 1);
        let backend = worker.backend();
        backend.stopping(&worker);
        let id = task.task_id();
        let (done, wait) = tokio::sync::oneshot::channel();
        turbo_tasks::spawn_thread(move || {
            let mut set = auto_hash_map::AutoSet::default();
            set.insert(id);
            worker.backend().invalidate_task(id, &worker);
            worker.backend().invalidate_tasks(&[id], &worker);
            worker.backend().invalidate_tasks_set(&set, &worker);
            worker.backend().invalidate_serialization(id, &worker);
            done.send(()).unwrap();
        });
        wait.await?;
        assert_eq!(*task.read_strongly_consistent().await?, 1);
        anyhow::Ok(())
    })
    .await;
    tt.stop_and_wait().await;
    result.unwrap();
}

#[turbo_tasks::value(transparent)]
struct Step(State<u32>);

#[turbo_tasks::function(operation, root)]
fn create_step() -> Vc<Step> {
    Step(State::new(1)).cell()
}

#[turbo_tasks::function(operation, root)]
async fn read_step(step: ResolvedVc<Step>) -> anyhow::Result<Vc<u32>> {
    Ok(Vc::cell(*step.await?.get()))
}

/// A task being drained can still change persistent state. Its dependent
/// must not remain clean with the old value in the shutdown snapshot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drain_state_invalidations_before_snapshot() {
    let (tt, dir) = create_tt("drain_state_invalidations_before_snapshot");
    let worker = tt.clone();
    let result = turbo_tasks::run_once(tt.clone(), async move {
        let step = create_step().resolve().strongly_consistent().await?;
        let read = read_step(step);
        assert_eq!(*read.read_strongly_consistent().await?, 1);
        worker.backend().stopping(&worker);
        step.await?.set(2);
        anyhow::Ok(())
    })
    .await;
    tt.stop_and_wait().await;
    result.unwrap();
    drop(tt);

    let reopened = util::reopen_tt_with_gc(&dir);
    let result = turbo_tasks::run_once(reopened.clone(), async move {
        let step = create_step().resolve().strongly_consistent().await?;
        assert_eq!(*step.await?.get(), 2);
        assert_eq!(*read_step(step).read_strongly_consistent().await?, 2);
        anyhow::Ok(())
    })
    .await;
    reopened.stop_and_wait().await;
    result.unwrap();
}
