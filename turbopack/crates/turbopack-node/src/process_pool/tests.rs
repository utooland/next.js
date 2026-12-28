use std::{
    path::PathBuf,
    sync::{Arc, Weak},
    time::Duration,
};

use anyhow::{Result, bail};
use bytes::Bytes;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use tokio::sync::{Barrier, Notify};
use turbo_rcstr::RcStr;
use turbo_tasks::{OperationVc, Vc};
use turbo_tasks_fs::{FileSystemPath, VirtualFileSystem};
use turbo_tasks_testing::{Registration, register, run_once_without_cache_check};

use crate::{
    AssetsForSourceMapping,
    backend::{CreatePoolOptions, NodePoolOptions},
    evaluate::{
        EvaluateArg, EvaluateContext, EvaluatePool, EvaluationInFlight, Operation, pull_operation,
        start_evaluation,
    },
    process_pool::{ChildProcessPool, IdleProcessQueue},
    source_map::StructuredError,
};

static REGISTRATION: Registration = register!();

fn test_worker(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("tests/{name}"))
}

/// Create a pool backed by the given test worker JS file.
async fn create_pool(worker: &str, concurrency: usize) -> Result<EvaluatePool> {
    Ok(create_pool_with_queue(worker, concurrency, true).await?.0)
}

/// Create a pool backed by the given test worker JS file, together with a weak reference to its
/// idle process queue, which tests can use to check that nothing keeps the queue alive.
async fn create_pool_with_queue(
    worker: &str,
    concurrency: usize,
    wait_for_locality: bool,
) -> Result<(EvaluatePool, Weak<IdleProcessQueue>)> {
    let vfs = VirtualFileSystem::new();
    let fs: Vc<Box<dyn turbo_tasks_fs::FileSystem>> = Vc::upcast(vfs);
    let fs = fs.to_resolved().await?;
    let root_path = FileSystemPath {
        fs,
        path: RcStr::default(),
    };

    let assets: Vc<AssetsForSourceMapping> = Vc::cell(Default::default());
    let assets = assets.to_resolved().await?;

    let pool = ChildProcessPool::new(
        CreatePoolOptions {
            cwd: std::env::current_dir()?,
            entrypoint: test_worker(worker),
            env: FxHashMap::default(),
            assets_for_source_mapping: assets,
            assets_root: root_path.clone(),
            project_dir: root_path,
            concurrency,
            debug: false,
            wait_for_locality,
        },
        // No idle process expires within a test.
        NodePoolOptions {
            idle_timeout: Duration::from_secs(3600),
            min_idle: 0,
        },
    );
    let idle_processes = Arc::downgrade(&pool.idle_processes);
    Ok((pool.into_evaluate_pool(), idle_processes))
}

/// Shorthand: create a pool with the echo worker.
async fn create_test_pool(concurrency: usize) -> Result<EvaluatePool> {
    create_pool("pool_test_worker.js", concurrency).await
}

/// Every response from the test worker includes the worker's PID, allowing
/// tests to verify whether the same OS process was reused across operations.
#[derive(Serialize, Deserialize, Debug)]
struct Echo {
    echo: serde_json::Value,
    pid: u32,
}

async fn send_recv(op: &mut Box<dyn Operation>, msg: serde_json::Value) -> Echo {
    op.send(Bytes::from(serde_json::to_vec(&msg).unwrap()))
        .await
        .unwrap();
    serde_json::from_slice(&op.recv().await.unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_pool_single_operation() {
    run_once_without_cache_check(&REGISTRATION, async {
        let pool = create_test_pool(2).await.unwrap();
        let mut op = pool.operation(None).await.unwrap();

        let msg = serde_json::json!({"hello": "world"});
        let resp = send_recv(&mut op, msg.clone()).await;

        assert_eq!(resp.echo, msg);
        assert!(resp.pid > 0);

        drop(op);

        let stats = pool.stats();
        assert_eq!(stats.bootup_count, 1);
        assert_eq!(stats.cold_operation_count, 1);
        assert_eq!(stats.warm_operation_count, 0);
    })
    .await;
}

#[test]
fn resource_tags_do_not_alias_an_empty_or_overwritten_slot() {
    use super::{RESOURCE_SLOTS, ResourceTag};

    let zero = ResourceTag::new(0);
    let collision = ResourceTag::new(RESOURCE_SLOTS as u64);
    let max = ResourceTag::new(u64::MAX);
    let mut history = vec![0; RESOURCE_SLOTS];
    assert_eq!(zero.slot, collision.slot);
    assert!(!zero.matches(&history));
    assert!(!max.matches(&history));
    history[zero.slot] = zero.value;
    assert!(zero.matches(&history));
    assert!(!collision.matches(&history));
    history[collision.slot] = collision.value;
    assert!(collision.matches(&history));
    assert!(!zero.matches(&history));
    history[max.slot] = max.value;
    assert!(max.matches(&history));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overwritten_hash_does_not_wait_for_locality() {
    run_once_without_cache_check(&REGISTRATION, async {
        let pool = create_test_pool(1).await.unwrap();
        let mut owner = pool.operation(Some(0)).await.unwrap();
        // Queue before releasing the only worker, so these requests take the contended path.
        // On each request the idle worker holds the colliding tag; the normal path can take
        // that worker immediately.
        for hash in [super::RESOURCE_SLOTS as u64, 0] {
            let operation = tokio::task::unconstrained(pool.operation(Some(hash)));
            let mut operation = std::pin::pin!(operation);
            assert!(futures::poll!(operation.as_mut()).is_pending());
            drop(owner);
            let std::task::Poll::Ready(result) = futures::poll!(operation.as_mut()) else {
                panic!("an overwritten resource waited for a preferred worker");
            };
            owner = result.unwrap();
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn free_capacity_can_use_an_idle_worker_without_the_resource() {
    run_once_without_cache_check(&REGISTRATION, async {
        let pool = create_test_pool(2).await.unwrap();
        let _owner = pool.operation(Some(1)).await.unwrap();
        let mut other = pool.operation(Some(2)).await.unwrap();
        let other_pid = send_recv(&mut other, serde_json::Value::Null).await.pid;
        drop(other);
        let operation = tokio::task::unconstrained(pool.operation(Some(1)));
        let mut operation = std::pin::pin!(operation);
        let std::task::Poll::Ready(result) = futures::poll!(operation.as_mut()) else {
            panic!("spare capacity waited for the busy worker");
        };
        let mut operation = result.unwrap();
        assert_eq!(
            send_recv(&mut operation, serde_json::Value::Null).await.pid,
            other_pid
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_dev_request_prefers_an_idle_owner_but_never_waits_for_one() {
    run_once_without_cache_check(&REGISTRATION, async {
        let (pool, _) = create_pool_with_queue("pool_test_worker.js", 2, false)
            .await
            .unwrap();
        let mut owner = pool.operation(Some(1)).await.unwrap();
        let owner_pid = send_recv(&mut owner, serde_json::Value::Null).await.pid;
        let mut other = pool.operation(Some(2)).await.unwrap();
        let other_pid = send_recv(&mut other, serde_json::Value::Null).await.pid;

        let mut waiter = Box::pin(tokio::task::unconstrained(pool.operation(Some(1))));
        assert!(futures::poll!(&mut waiter).is_pending());
        drop(other);
        let std::task::Poll::Ready(result) = futures::poll!(&mut waiter) else {
            panic!("queued dev request waited for a busy worker");
        };
        let mut fallback = result.unwrap();
        assert_eq!(
            send_recv(&mut fallback, serde_json::Value::Null).await.pid,
            other_pid
        );

        // Only the original worker has seen resource 3. Prefer it when both are idle.
        drop(owner);
        let mut owner = pool.operation(Some(3)).await.unwrap();
        assert_eq!(
            send_recv(&mut owner, serde_json::Value::Null).await.pid,
            owner_pid
        );
        drop(owner);
        drop(fallback);
        // Exercise both owners so the normal heap order cannot satisfy both requests.
        for (resource, expected_pid) in [(3, owner_pid), (2, other_pid)] {
            let mut preferred = pool.operation(Some(resource)).await.unwrap();
            assert_eq!(
                send_recv(&mut preferred, serde_json::Value::Null).await.pid,
                expected_pid
            );
        }
    })
    .await;
}

// Both slots are occupied. After the other worker returns, the waiter has its FIFO
// permit and an idle worker is available, but the matching worker is still busy.
async fn enter_locality_wait(
    pool: &EvaluatePool,
    other: Box<dyn Operation>,
) -> futures::future::BoxFuture<'_, Result<Box<dyn Operation>>> {
    let mut waiter = Box::pin(tokio::task::unconstrained(pool.operation(Some(1))));
    assert!(futures::poll!(waiter.as_mut()).is_pending());
    assert_eq!(pool.stats().queued_tasks, 3);
    drop(other);
    assert!(futures::poll!(waiter.as_mut()).is_pending());
    assert_eq!(pool.stats().queued_tasks, 2);
    waiter
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canceling_locality_wait_releases_its_permit_and_backlog_entry() {
    run_once_without_cache_check(&REGISTRATION, async {
        let pool = create_test_pool(2).await.unwrap();
        let owner = pool.operation(Some(1)).await.unwrap();
        let other = pool.operation(Some(2)).await.unwrap();
        let waiter = enter_locality_wait(&pool, other).await;
        let before = pool.stats();
        drop(waiter);
        let after = pool.stats();
        assert_eq!(after.queued_tasks, 1);
        assert_eq!(after.warm_operation_count, before.warm_operation_count);
        assert_eq!(after.cold_operation_count, before.cold_operation_count);

        let replacement = tokio::time::timeout(Duration::from_secs(5), pool.operation(None))
            .await
            .unwrap()
            .unwrap();
        drop(replacement);
        drop(owner);
        assert_eq!(pool.stats().queued_tasks, 0);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn locality_wait_reuses_a_returning_owner_or_times_out_to_an_idle_worker() {
    run_once_without_cache_check(&REGISTRATION, async {
        for release_owner in [true, false] {
            let pool = create_test_pool(2).await.unwrap();
            let mut owner = pool.operation(Some(1)).await.unwrap();
            let owner_pid = send_recv(&mut owner, serde_json::Value::Null).await.pid;
            let mut other = pool.operation(Some(2)).await.unwrap();
            let other_pid = send_recv(&mut other, serde_json::Value::Null).await.pid;
            let waiter = enter_locality_wait(&pool, other).await;
            let mut owner = Some(owner);
            let expected = if release_owner {
                drop(owner.take());
                owner_pid
            } else {
                other_pid
            };
            let mut selected = tokio::time::timeout(Duration::from_secs(5), waiter)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                send_recv(&mut selected, serde_json::Value::Null).await.pid,
                expected
            );
            drop(selected);
            drop(owner);
            assert_eq!(pool.stats().queued_tasks, 0);
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn locality_keeps_global_fifo_order() {
    run_once_without_cache_check(&REGISTRATION, async {
        let pool = create_test_pool(1).await.unwrap();
        let owner = pool.operation(Some(1)).await.unwrap();
        let mut unrelated = Box::pin(pool.operation(None));
        let mut sibling = Box::pin(pool.operation(Some(1)));
        assert!(futures::poll!(&mut unrelated).is_pending());
        assert!(futures::poll!(&mut sibling).is_pending());
        drop(owner);
        assert!(futures::poll!(&mut sibling).is_pending());
        drop(
            tokio::time::timeout(Duration::from_secs(5), unrelated)
                .await
                .unwrap()
                .unwrap(),
        );
        drop(
            tokio::time::timeout(Duration::from_secs(5), sibling)
                .await
                .unwrap()
                .unwrap(),
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn can_reuse_either_worker_which_has_seen_the_resource() {
    run_once_without_cache_check(&REGISTRATION, async {
        let pool = create_test_pool(2).await.unwrap();
        let mut first = pool.operation(Some(1)).await.unwrap();
        let first_pid = send_recv(&mut first, serde_json::Value::Null).await.pid;
        let mut second = pool.operation(Some(1)).await.unwrap();
        let second_pid = send_recv(&mut second, serde_json::Value::Null).await.pid;
        assert_ne!(first_pid, second_pid);

        drop(first);
        let mut use_first = pool.operation(Some(1)).await.unwrap();
        assert_eq!(
            send_recv(&mut use_first, serde_json::Value::Null).await.pid,
            first_pid
        );
        drop(second);
        let mut use_second = pool.operation(Some(1)).await.unwrap();
        assert_eq!(
            send_recv(&mut use_second, serde_json::Value::Null)
                .await
                .pid,
            second_pid
        );
    })
    .await;
}

/// A process that the worker spawns with inherited stdin (like a loader running a tool) must not
/// get the channel: reading its stdin would steal messages, and never reach EOF.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_pool_child_of_worker_inherits_empty_stdin() {
    run_once_without_cache_check(&REGISTRATION, async {
        let pool = create_test_pool(1).await.unwrap();
        let mut op = pool.operation(None).await.unwrap();

        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            send_recv(&mut op, serde_json::json!({"readInheritedStdin": true})),
        )
        .await
        .expect("reading the inherited stdin should reach EOF right away");
        assert_eq!(resp.echo, serde_json::json!(0));
    })
    .await;
}

/// When the worker exits, `recv` fails right away, even if a process the worker spawned keeps the
/// channel open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_pool_recv_fails_when_worker_exits_with_channel_held_open() {
    run_once_without_cache_check(&REGISTRATION, async {
        let pool = create_test_pool(1).await.unwrap();
        let mut op = pool.operation(None).await.unwrap();

        op.send(Bytes::from(
            serde_json::to_vec(&serde_json::json!({"exitKeepingChannelOpen": true})).unwrap(),
        ))
        .await
        .unwrap();
        // The process keeping the channel open lives for 15s, and without detecting the exit,
        // `recv` would wait for its 5 minute timeout.
        let result = tokio::time::timeout(std::time::Duration::from_secs(10), op.recv())
            .await
            .expect("recv should fail soon after the worker exits");
        let err = result.expect_err("the worker exited without replying");
        assert!(
            format!("{err:?}").contains("without sending a message"),
            "unexpected error: {err:?}"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_pool_process_reuse() {
    run_once_without_cache_check(&REGISTRATION, async {
        let pool = create_test_pool(2).await.unwrap();

        // First operation — spawns a new process.
        let pid1 = {
            let mut op = pool.operation(None).await.unwrap();
            let resp = send_recv(&mut op, serde_json::json!({"round": 1})).await;
            resp.pid
            // op is dropped here, returning the process to the idle queue.
        };

        let stats = pool.stats();
        assert_eq!(stats.bootup_count, 1);
        assert_eq!(stats.cold_operation_count, 1);

        // Second operation — should reuse the same process.
        let pid2 = {
            let mut op = pool.operation(None).await.unwrap();
            let resp = send_recv(&mut op, serde_json::json!({"round": 2})).await;
            resp.pid
        };

        assert_eq!(
            pid1, pid2,
            "expected the second operation to reuse the same process"
        );

        let stats = pool.stats();
        assert_eq!(
            stats.bootup_count, 1,
            "no new process should have been spawned"
        );
        assert_eq!(
            stats.warm_operation_count, 1,
            "second op should be warm (reused)"
        );
        assert_eq!(
            stats.cold_operation_count, 1,
            "only the first op should be cold"
        );
    })
    .await;
}

#[cfg(all(feature = "process_pool", not(feature = "worker_pool")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_pool_pre_warm() {
    run_once_without_cache_check(&REGISTRATION, async {
        let pool = create_test_pool(2).await.unwrap();

        // Pre-warm spawns a process in the background.
        pool.pre_warm();

        // Wait for the pre-warmed process to finish booting.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if pool.stats().bootup_count == 1 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "pre_warm did not complete within timeout"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        assert_eq!(pool.stats().workers, 1);

        // The first operation should pick up the pre-warmed idle process,
        // registering as a warm (not cold) operation.
        let mut op = pool.operation(None).await.unwrap();
        let resp = send_recv(&mut op, serde_json::json!({"pre_warmed": true})).await;
        assert_eq!(resp.echo, serde_json::json!({"pre_warmed": true}));

        drop(op);

        let stats = pool.stats();
        assert_eq!(
            stats.bootup_count, 1,
            "no additional process should have been spawned"
        );
        assert_eq!(
            stats.warm_operation_count, 1,
            "operation should have reused the pre-warmed process"
        );
        assert_eq!(stats.cold_operation_count, 0, "no cold operations expected");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_pool_concurrent_operations() {
    run_once_without_cache_check(&REGISTRATION, async {
        let pool = create_test_pool(2).await.unwrap();

        // Force two separate processes into the idle pool by holding the first
        // operation open while starting the second. This prevents the pool from
        // reusing the first process for the second request.
        let pid1;
        let pid2;
        {
            let mut op1 = pool.operation(None).await.unwrap();
            // op1 is still held, so the pool must spawn a second process.
            let mut op2 = pool.operation(None).await.unwrap();
            pid1 = send_recv(&mut op1, serde_json::json!({"warmup": 1}))
                .await
                .pid;
            pid2 = send_recv(&mut op2, serde_json::json!({"warmup": 2}))
                .await
                .pid;
        }
        assert_ne!(
            pid1, pid2,
            "holding two operations should use different processes"
        );

        let stats = pool.stats();
        assert_eq!(stats.bootup_count, 2);
        assert_eq!(stats.cold_operation_count, 2);

        // Both processes are now idle. Run two operations concurrently — they
        // should each pick up one of the idle processes. Neither may finish before the other
        // has a process, or both could use the same one.
        let both_started = Barrier::new(2);
        let (r1, r2) = tokio::join!(
            async {
                let mut op = pool.operation(None).await.unwrap();
                both_started.wait().await;
                send_recv(&mut op, serde_json::json!({"task": "a"})).await
            },
            async {
                let mut op = pool.operation(None).await.unwrap();
                both_started.wait().await;
                send_recv(&mut op, serde_json::json!({"task": "b"})).await
            }
        );

        assert_eq!(r1.echo, serde_json::json!({"task": "a"}));
        assert_eq!(r2.echo, serde_json::json!({"task": "b"}));
        assert_ne!(
            r1.pid, r2.pid,
            "expected concurrent operations to use different processes"
        );
        // Both PIDs should match the original two processes (reuse, no new spawns).
        assert!(
            (r1.pid == pid1 || r1.pid == pid2) && (r2.pid == pid1 || r2.pid == pid2),
            "expected concurrent operations to reuse the pre-existing processes"
        );

        let stats = pool.stats();
        assert_eq!(
            stats.bootup_count, 2,
            "no new processes should have been spawned"
        );
        assert_eq!(
            stats.warm_operation_count, 2,
            "both concurrent ops should be warm"
        );
    })
    .await;
}

#[cfg(all(feature = "process_pool", not(feature = "worker_pool")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_pool_pre_warm_failure() {
    run_once_without_cache_check(&REGISTRATION, async {
        let pool = create_pool("pool_test_broken_worker.js", 2).await.unwrap();

        // Pre-warm with a worker that exits immediately (startup failure).
        pool.pre_warm();

        // Wait for the pre_warm task to observe the failure. Since the worker
        // exits right away, this should resolve quickly. We poll until workers
        // returns to 0 (the error path calls remove_worker).
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let stats = pool.stats();
            // add_booting_worker sets workers=1, booting_workers=1.
            // On failure: finished_booting_worker + remove_worker resets both to 0.
            if stats.workers == 0 && stats.booting_workers == 0 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "pre_warm failure was not cleaned up within timeout"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        let stats = pool.stats();
        assert_eq!(
            stats.bootup_count, 0,
            "failed boot should not count as successful"
        );
        assert_eq!(
            stats.workers, 0,
            "failed pre_warm should not leave phantom workers"
        );
        assert_eq!(stats.booting_workers, 0);
    })
    .await;
}

#[cfg(all(feature = "process_pool", not(feature = "worker_pool")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_pool_drop_during_pre_warm() {
    run_once_without_cache_check(&REGISTRATION, async {
        let (pool, idle_processes) = create_pool_with_queue("pool_test_worker.js", 2, true)
            .await
            .unwrap();

        pool.pre_warm();
        drop(pool);

        // Dropping the pool drops its idle queue: pre-warming and the idle reaper only hold weak
        // references to it. The pre-warmed process is killed once it has booted, because it can't
        // be returned to the queue anymore.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        while idle_processes.strong_count() > 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the idle queue is still referenced after pre-warming"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
}

/// Handles the messages of an evaluation in `pool_test_worker.js`.
#[derive(Default)]
struct TestEvaluateContext {
    /// `info()` fails.
    fail_info: bool,
    /// `request()` notifies this, and never answers.
    hang_request: Option<Arc<Notify>>,
}

impl EvaluateContext for TestEvaluateContext {
    type InfoMessage = serde_json::Value;
    type RequestMessage = serde_json::Value;
    type ResponseMessage = serde_json::Value;
    type State = ();
    type Output = ();

    fn pool(&self) -> OperationVc<EvaluatePool> {
        unreachable!()
    }

    fn args(&self) -> &[EvaluateArg] {
        unreachable!()
    }

    fn cwd(&self) -> Vc<FileSystemPath> {
        unreachable!()
    }

    async fn emit_error(&self, error: StructuredError, _pool: &EvaluatePool) -> Result<()> {
        panic!("unexpected error from the worker: {error:?}")
    }

    async fn info(
        &self,
        _state: &mut (),
        _data: Self::InfoMessage,
        _pool: &EvaluatePool,
    ) -> Result<()> {
        if self.fail_info {
            bail!("handling the info message failed");
        }
        Ok(())
    }

    async fn request(
        &self,
        _state: &mut (),
        _data: Self::RequestMessage,
        _pool: &EvaluatePool,
    ) -> Result<Self::ResponseMessage> {
        if let Some(received) = &self.hang_request {
            received.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(serde_json::Value::Null)
    }

    async fn finish(&self, _state: (), _pool: &EvaluatePool) -> Result<()> {
        Ok(())
    }
}

/// Starts an evaluation in `pool_test_worker.js`, see its `evaluate` for the args.
async fn start_test_evaluation(pool: &EvaluatePool, mode: &str, tag: &str) -> EvaluationInFlight {
    let message = serde_json::json!({"type": "evaluate", "args": [mode, tag]});
    start_evaluation(
        pool.operation(None).await.unwrap(),
        Bytes::from(serde_json::to_vec(&message).unwrap()),
    )
    .await
    .unwrap()
}

/// Runs an evaluation that answers its request, and returns the PID of the process that ran it.
async fn evaluate_request(pool: &EvaluatePool, tag: &str) -> u32 {
    let mut evaluation = start_test_evaluation(pool, "request", tag).await;
    let data = tokio::time::timeout(
        Duration::from_secs(10),
        pull_operation(
            &mut evaluation,
            pool,
            &TestEvaluateContext::default(),
            &mut (),
        ),
    )
    .await
    .expect("the evaluation should not wait behind an abandoned one")
    .unwrap()
    .expect("the evaluation should end");
    let end: serde_json::Value = serde_json::from_str(&data).unwrap();
    assert_eq!(end["tag"], tag, "the end should belong to this evaluation");
    end["pid"].as_u64().unwrap() as u32
}

/// An evaluation that answers its request ends normally, and its process is reused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_pool_reuses_process_after_evaluation_end() {
    run_once_without_cache_check(&REGISTRATION, async {
        let pool = create_test_pool(1).await.unwrap();
        let first = evaluate_request(&pool, "first").await;
        let second = evaluate_request(&pool, "second").await;
        assert_eq!(first, second, "the process should be reused");
        assert_eq!(pool.stats().bootup_count, 1);
    })
    .await;
}

/// When an evaluation fails while the worker waits for the reply to a request, the worker's
/// evaluation never ends. Its process must not be reused: later evaluations would wait behind it,
/// or receive its messages.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_pool_does_not_reuse_process_after_failed_evaluation() {
    run_once_without_cache_check(&REGISTRATION, async {
        let pool = create_test_pool(1).await.unwrap();
        let mut evaluation = start_test_evaluation(&pool, "info-then-request", "failed").await;
        let evaluate_context = TestEvaluateContext {
            fail_info: true,
            ..Default::default()
        };
        pull_operation(&mut evaluation, &pool, &evaluate_context, &mut ())
            .await
            .expect_err("handling the info message fails");
        drop(evaluation);

        evaluate_request(&pool, "next").await;
        assert_eq!(pool.stats().bootup_count, 2);
    })
    .await;
}

/// Like `test_pool_does_not_reuse_process_after_failed_evaluation`, when the evaluation is
/// dropped while it answers a request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_pool_does_not_reuse_process_after_dropped_evaluation() {
    run_once_without_cache_check(&REGISTRATION, async {
        let pool = create_test_pool(1).await.unwrap();
        let mut evaluation = start_test_evaluation(&pool, "request", "dropped").await;
        let request_received = Arc::new(Notify::new());
        let evaluate_context = TestEvaluateContext {
            hang_request: Some(Arc::clone(&request_received)),
            ..Default::default()
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut state = ();
            tokio::select! {
                _ = pull_operation(&mut evaluation, &pool, &evaluate_context, &mut state) => {
                    panic!("the request is never answered")
                }
                _ = request_received.notified() => {}
            }
        })
        .await
        .expect("the request should be received");
        drop(evaluation);

        evaluate_request(&pool, "next").await;
        assert_eq!(pool.stats().bootup_count, 2);
    })
    .await;
}
