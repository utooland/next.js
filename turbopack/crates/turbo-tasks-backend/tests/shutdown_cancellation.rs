#![feature(arbitrary_self_types)]
#![allow(clippy::needless_return)] // tokio macro-generated code doesn't respect this

//! Regression tests for shutdown cancellation interacting with strongly consistent reads:
//! 1. Launching a new persistent child task during shutdown
//!    (`shutdown_unblocks_read_of_canceled_child`).
//! 2. Canceling an invalidated (`Dirty`) transient task during shutdown
//!    (`shutdown_unblocks_read_of_canceled_dirty_transient_task`).
//! 3. An already-executing upstream task finishing during shutdown and invalidating a dependent
//!    task that was already canceled (`InProgressState::Canceled`)
//!    (`shutdown_unblocks_read_when_in_flight_task_invalidates_already_canceled_dependent`),
//!    verifying both non-hanging shutdown and cache correctness on reopen.

mod util;

use std::{
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use anyhow::Result;
use tokio::sync::Barrier;
use turbo_tasks::{Invalidator, TaskInput, TransientValue, TurboTasks, Vc};
use turbo_tasks_backend::TurboTasksBackend;

use crate::util::{create_tt, reopen_tt_with_gc};

/// Rendezvous between the task and the test: the task waits here, the test joins once it is ready
/// to shut down, and both proceed. Two barriers rather than one so the test can shut down
/// *between* them, which is what puts the child's dispatch after `stopped` is set.
static PARKED: LazyLock<Barrier> = LazyLock::new(|| Barrier::new(2));
static RELEASED: LazyLock<Barrier> = LazyLock::new(|| Barrier::new(2));

/// Launched only after shutdown has started, so it is cancelled before it executes.
#[turbo_tasks::function]
fn launched_during_shutdown() -> Vc<u32> {
    Vc::cell(42)
}

#[turbo_tasks::function(operation, root)]
async fn pauses_then_launches_a_child() -> Result<Vc<u32>> {
    PARKED.wait().await;
    RELEASED.wait().await;
    // Dispatched after `stopped` is set, so this child is cancelled rather than run. Reading it
    // must surface that rather than hang.
    Ok(Vc::cell(*launched_during_shutdown().await?))
}

/// A strongly consistent read whose task launches a child during shutdown.
///
/// The read is expected to fail — the child is cancelled. What must not happen is
/// `stop_and_wait` blocking forever on the reader's foreground job.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_unblocks_read_of_canceled_child() {
    let (tt, _persistence_dir) = create_tt("shutdown_unblocks_read_of_canceled_child");

    let tt_reader: Arc<TurboTasks<TurboTasksBackend>> = tt.clone();
    let reader = tokio::spawn(async move {
        let _ = turbo_tasks::run_once(tt_reader.clone(), async move {
            // An error is the expected outcome once the child is cancelled; returning at all is
            // the property under test.
            let _ = pauses_then_launches_a_child()
                .read_strongly_consistent()
                .await;
            anyhow::Ok(())
        })
        .await;
    });

    // Wait for the task to park, so shutdown lands between its two barriers.
    PARKED.wait().await;

    let tt_stop = tt.clone();
    let stop = tokio::spawn(async move { tt_stop.stop_and_wait().await });
    // Let shutdown set `stopped` before releasing the task, so its child is dispatched into a
    // stopping backend. The task then runs to completion — turbo-tasks does not cancel a task
    // that is already executing — and only the cancelled child can strand the reader.
    tokio::time::sleep(Duration::from_millis(50)).await;
    RELEASED.wait().await;

    tokio::time::timeout(Duration::from_secs(30), stop)
        .await
        .expect("stop_and_wait hung: a cancelled task stranded a strongly consistent reader")
        .unwrap();

    tokio::time::timeout(Duration::from_secs(30), reader)
        .await
        .expect("the strongly consistent read never returned after shutdown")
        .unwrap();
}

static TRANSIENT_PARKED: LazyLock<Barrier> = LazyLock::new(|| Barrier::new(2));
static TRANSIENT_RELEASED: LazyLock<Barrier> = LazyLock::new(|| Barrier::new(2));
static TRANSIENT_INVALIDATOR: LazyLock<Mutex<Option<Invalidator>>> =
    LazyLock::new(|| Mutex::new(None));
static TRANSIENT_RUNS: AtomicU32 = AtomicU32::new(0);

#[turbo_tasks::function]
fn dirtyable_transient_leaf(token: TransientValue<u32>) -> Vc<u32> {
    *TRANSIENT_INVALIDATOR.lock().unwrap() = turbo_tasks::get_invalidator();
    let n = TRANSIENT_RUNS.fetch_add(1, Ordering::SeqCst) + 1;
    Vc::cell(*token + n)
}

#[turbo_tasks::function(operation, root)]
async fn transient_root_op(token: TransientValue<u32>) -> Result<Vc<u32>> {
    let leaf = dirtyable_transient_leaf(token);
    assert!(
        leaf.is_transient(),
        "leaf task must carry TRANSIENT_TASK_BIT"
    );
    Ok(Vc::cell(*leaf.await?))
}

/// Canceling a previously executed, invalidated (`Dirty`) transient task during shutdown must
/// clear its dirty state (`update_dirty_state(None)`) so aggregating ancestors drop
/// `dirty_container_count` to zero and unblock any `ReadConsistency::Strong` reader.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_unblocks_read_of_canceled_dirty_transient_task() {
    let (tt, _persistence_dir) = create_tt("shutdown_unblocks_canceled_dirty_transient");

    let first_val = turbo_tasks::run_once(tt.clone(), async move {
        Ok(*transient_root_op(TransientValue::new(10))
            .read_strongly_consistent()
            .await?)
    })
    .await
    .unwrap();
    assert_eq!(first_val, 11);

    let tt_reader: Arc<TurboTasks<TurboTasksBackend>> = tt.clone();
    let reader = tokio::spawn(async move {
        let _ = turbo_tasks::run_once(tt_reader, async move {
            TRANSIENT_PARKED.wait().await;
            TRANSIENT_RELEASED.wait().await;
            let _ = transient_root_op(TransientValue::new(10))
                .read_strongly_consistent()
                .await;
            anyhow::Ok(())
        })
        .await;
    });
    TRANSIENT_PARKED.wait().await;

    let inv = TRANSIENT_INVALIDATOR
        .lock()
        .unwrap()
        .take()
        .expect("captured invalidator");
    inv.invalidate(&*tt);

    let tt_stop = tt.clone();
    let stop = tokio::spawn(async move { tt_stop.stop_and_wait().await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    TRANSIENT_RELEASED.wait().await;

    tokio::time::timeout(Duration::from_secs(10), stop)
        .await
        .expect("stop_and_wait hung: canceled dirty transient task remained Dirty")
        .unwrap();

    tokio::time::timeout(Duration::from_secs(10), reader)
        .await
        .expect("strongly consistent reader on transient subgraph never returned after shutdown")
        .unwrap();
}

static UPSTREAM_PARKED: LazyLock<Barrier> = LazyLock::new(|| Barrier::new(2));
static UPSTREAM_RELEASED: LazyLock<Barrier> = LazyLock::new(|| Barrier::new(2));
static UPSTREAM_INV: LazyLock<Mutex<Option<Invalidator>>> = LazyLock::new(|| Mutex::new(None));
static DEPENDENT_INV: LazyLock<Mutex<Option<Invalidator>>> = LazyLock::new(|| Mutex::new(None));
static UPSTREAM_GEN: AtomicU32 = AtomicU32::new(0);

#[turbo_tasks::function]
async fn upstream_cell_producer() -> Result<Vc<u32>> {
    *UPSTREAM_INV.lock().unwrap() = turbo_tasks::get_invalidator();
    let g = UPSTREAM_GEN.load(Ordering::SeqCst);
    if g == 1 {
        UPSTREAM_PARKED.wait().await;
        UPSTREAM_RELEASED.wait().await;
    }
    Ok(Vc::cell(if g == 0 { 1 } else { 2 }))
}

#[turbo_tasks::function]
async fn dependent_graph_task() -> Result<Vc<u32>> {
    *DEPENDENT_INV.lock().unwrap() = turbo_tasks::get_invalidator();
    let v = *upstream_cell_producer().await?;
    Ok(Vc::cell(v * 10))
}

#[turbo_tasks::function(operation, root)]
async fn dependent_root_op() -> Result<Vc<u32>> {
    Ok(Vc::cell(*dependent_graph_task().await?))
}

/// When an already-executing upstream task finishes during shutdown and updates its cell, any
/// dependent task that was already canceled by shutdown (`InProgressState::Canceled`) must not be
/// flipped back to current-session `Dirty` (as `has_in_progress()` prevents re-scheduling it in the
/// stopping session), while still re-executing cleanly when the persisted DB is reopened.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_unblocks_read_when_in_flight_task_invalidates_already_canceled_dependent() {
    let (tt, persistence_dir) = create_tt("shutdown_dirty_after_canceled_dependent");

    let first = turbo_tasks::run_once(tt.clone(), async move {
        Ok(*dependent_root_op().read_strongly_consistent().await?)
    })
    .await
    .unwrap();
    assert_eq!(first, 10);

    UPSTREAM_GEN.store(1, Ordering::SeqCst);
    UPSTREAM_INV
        .lock()
        .unwrap()
        .take()
        .expect("captured upstream invalidator")
        .invalidate(&*tt);

    let tt_reader = tt.clone();
    let reader = tokio::spawn(async move {
        let _ = turbo_tasks::run_once(tt_reader, async move {
            let _ = dependent_root_op().read_strongly_consistent().await;
            anyhow::Ok(())
        })
        .await;
    });
    UPSTREAM_PARKED.wait().await;

    let (inv_ready_tx, inv_ready_rx) = tokio::sync::oneshot::channel();
    let (inv_go_tx, inv_go_rx) = tokio::sync::oneshot::channel();
    let (inv_done_tx, inv_done_rx) = tokio::sync::oneshot::channel();
    let tt_inv_runner = tt.clone();
    let tt_for_inv = tt.clone();
    tokio::spawn(async move {
        let _ = turbo_tasks::run_once(tt_inv_runner, async move {
            let _ = inv_ready_tx.send(());
            let _ = inv_go_rx.await;
            DEPENDENT_INV
                .lock()
                .unwrap()
                .take()
                .expect("captured dependent invalidator")
                .invalidate(&*tt_for_inv);
            let _ = inv_done_tx.send(());
            anyhow::Ok(())
        })
        .await;
    });
    inv_ready_rx.await.unwrap();

    let tt_stop = tt.clone();
    let stop = tokio::spawn(async move { tt_stop.stop_and_wait().await });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let _ = inv_go_tx.send(());
    inv_done_rx.await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    UPSTREAM_RELEASED.wait().await;

    tokio::time::timeout(Duration::from_secs(10), stop)
        .await
        .expect(
            "stop_and_wait hung: in-flight cell update re-dirtied an already-Canceled dependent",
        )
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), reader)
        .await
        .expect("strongly consistent reader hung on (Canceled, Dirty) dependent")
        .unwrap();
    drop(tt);

    // Reopen the persisted database in a fresh session (without pausing upstream) and verify the
    // canceled dependent was not poisoned and recomputes against the updated upstream value (20).
    UPSTREAM_GEN.store(2, Ordering::SeqCst);
    let reopened = reopen_tt_with_gc(&persistence_dir);
    let second = turbo_tasks::run_once(reopened.clone(), async move {
        Ok(*dependent_root_op().read_strongly_consistent().await?)
    })
    .await
    .unwrap();
    assert_eq!(second, 20);
    reopened.stop_and_wait().await;
}
