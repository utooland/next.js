use std::{
    future::Future,
    io,
    path::{Path, PathBuf},
    sync::{
        LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use futures::stream::{FuturesUnordered, StreamExt};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};
use tokio_fs_ext::{
    offload::{self, FsOffload},
    watch,
};

pub trait WasmWatchLifecycle {
    fn watch_dir(
        &self,
        watch_id: u64,
        path: PathBuf,
        recursive: bool,
        cb: Box<dyn Fn(watch::event::Event) + Send + Sync + 'static>,
    ) -> impl Future<Output = io::Result<()>>;

    fn unwatch_dir(&self, watch_id: u64);
}

enum WatchLifecycleOp {
    Watch {
        watch_id: u64,
        path: PathBuf,
        recursive: bool,
        cb: Box<dyn Fn(watch::event::Event) + Send + Sync + 'static>,
        sender: oneshot::Sender<io::Result<()>>,
    },
    Unwatch {
        watch_id: u64,
        sender: Option<oneshot::Sender<()>>,
    },
}

static WASM_FS_OFFLOAD: LazyLock<(Mutex<Option<offload::Server>>, offload::Client)> =
    LazyLock::new(|| {
        let (server, client) = offload::split();
        (Mutex::new(Some(server)), client)
    });

static WASM_WATCH_LIFECYCLE: LazyLock<(
    Mutex<Option<mpsc::UnboundedReceiver<WatchLifecycleOp>>>,
    mpsc::UnboundedSender<WatchLifecycleOp>,
)> = LazyLock::new(|| {
    let (tx, rx) = mpsc::unbounded_channel();
    (Mutex::new(Some(rx)), tx)
});

static HAS_MANAGED_WATCHER: AtomicBool = AtomicBool::new(false);
static NEXT_WASM_WATCH_ID: AtomicU64 = AtomicU64::new(1);

pub static CLIENT: LazyLock<offload::Client> = LazyLock::new(|| WASM_FS_OFFLOAD.1.clone());

pub(crate) fn next_watch_id() -> u64 {
    NEXT_WASM_WATCH_ID.fetch_add(1, Ordering::Relaxed)
}

pub(crate) async fn watch_dir(
    watch_id: u64,
    path: &Path,
    recursive: bool,
    cb: impl Fn(watch::event::Event) + Send + Sync + 'static,
) -> io::Result<()> {
    if !HAS_MANAGED_WATCHER.load(Ordering::Acquire) {
        return CLIENT.watch_dir(path, recursive, cb).await;
    }

    let (sender, receiver) = oneshot::channel();
    WASM_WATCH_LIFECYCLE
        .1
        .send(WatchLifecycleOp::Watch {
            watch_id,
            path: path.to_path_buf(),
            recursive,
            cb: Box::new(cb),
            sender,
        })
        .map_err(|_| io::Error::from(io::ErrorKind::ConnectionAborted))?;

    receiver
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::ConnectionAborted))?
}

pub(crate) async fn unwatch_dir_and_wait(watch_id: u64) {
    if !HAS_MANAGED_WATCHER.load(Ordering::Acquire) {
        return;
    }

    let (sender, receiver) = oneshot::channel();
    if WASM_WATCH_LIFECYCLE
        .1
        .send(WatchLifecycleOp::Unwatch {
            watch_id,
            sender: Some(sender),
        })
        .is_ok()
    {
        let _ = receiver.await;
    }
}

pub(crate) fn unwatch_dir_detached(watch_id: u64) {
    if !HAS_MANAGED_WATCHER.load(Ordering::Acquire) {
        return;
    }

    let _ = WASM_WATCH_LIFECYCLE.1.send(WatchLifecycleOp::Unwatch {
        watch_id,
        sender: None,
    });
}

async fn serve_watch_lifecycle(
    mut rx: mpsc::UnboundedReceiver<WatchLifecycleOp>,
    watcher: impl WasmWatchLifecycle,
) {
    let watcher = &watcher;
    let mut watch_tasks = FuturesUnordered::new();

    loop {
        tokio::select! {
            op = rx.recv() => {
                match op {
                    Some(WatchLifecycleOp::Watch {
                        watch_id,
                        path,
                        recursive,
                        cb,
                        sender,
                    }) => {
                        // Invoke `watcher.watch_dir` synchronously when dequeued so implementations
                        // can record the `Starting` slot before any subsequent `Unwatch` in the
                        // FIFO channel is processed.
                        let watch_fut = watcher.watch_dir(watch_id, path, recursive, cb);
                        watch_tasks.push(async move {
                            let _ = sender.send(watch_fut.await);
                        });
                    }
                    Some(WatchLifecycleOp::Unwatch { watch_id, sender }) => {
                        watcher.unwatch_dir(watch_id);
                        if let Some(sender) = sender {
                            let _ = sender.send(());
                        }
                    }
                    None => {
                        while watch_tasks.next().await.is_some() {}
                        break;
                    }
                }
            }
            Some(()) = watch_tasks.next() => {}
        }
    }
}

pub async fn server(offload: impl FsOffload) {
    let mut server = WASM_FS_OFFLOAD
        .0
        .lock()
        .take()
        .expect("WASM filesystem offload server can only be started once");
    server.serve(offload).await
}

pub async fn server_with_watcher(offload: impl FsOffload, watcher: impl WasmWatchLifecycle) {
    let mut server = WASM_FS_OFFLOAD
        .0
        .lock()
        .take()
        .expect("WASM filesystem offload server can only be started once");
    let watch_rx = WASM_WATCH_LIFECYCLE
        .0
        .lock()
        .take()
        .expect("WASM filesystem watch lifecycle server can only be started once");
    HAS_MANAGED_WATCHER.store(true, Ordering::Release);
    futures::future::join(
        server.serve(offload),
        serve_watch_lifecycle(watch_rx, watcher),
    )
    .await;
}
