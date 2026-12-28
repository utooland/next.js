use std::sync::{Arc, LazyLock};

use bytes::Bytes;
use tokio::sync::mpsc;
use wasm_bindgen::prelude::*;

use crate::{
    ids::{TaskId, WorkerId},
    worker_creation::PendingCreations,
    worker_pool::{
        WorkerOptions,
        operation::{TaskMessage, WORKER_POOL_OPERATION},
    },
};

pub enum WorkerOperation {
    Create(WebWorkerCreation),
    Terminate(WebWorkerTermination),
}

static WORKER_CHANNEL: LazyLock<(
    mpsc::UnboundedSender<WorkerOperation>,
    std::sync::Mutex<Option<mpsc::UnboundedReceiver<WorkerOperation>>>,
)> = LazyLock::new(|| {
    let (tx, rx) = mpsc::unbounded_channel();
    (tx, std::sync::Mutex::new(Some(rx)))
});

static PENDING_CREATIONS: LazyLock<Arc<PendingCreations<Arc<WorkerOptions>>>> =
    LazyLock::new(|| {
        WORKER_POOL_OPERATION
            .worker_channels
            .pending_creations(terminate_worker_thread)
    });

pub fn worker_created(worker_id: u32) {
    PENDING_CREATIONS.created(WorkerId(worker_id));
}

#[wasm_bindgen(js_name = "workerCreationFailed")]
pub fn worker_creation_failed(worker_id: u32, reason: String) -> bool {
    WORKER_POOL_OPERATION.worker_channels.creation_failed(
        &PENDING_CREATIONS,
        WorkerId(worker_id),
        reason,
    )
}

#[wasm_bindgen(js_name = "workerExited")]
pub fn worker_exited(worker_id: u32) {
    WORKER_POOL_OPERATION
        .worker_channels
        .worker_exited(WorkerId(worker_id));
}

pub async fn register_worker_scheduler(creator: js_sys::Function, terminator: js_sys::Function) {
    let Some(mut rx) = WORKER_CHANNEL.1.lock().unwrap().take() else {
        return;
    };
    while let Some(op) = rx.recv().await {
        match op {
            WorkerOperation::Create(creation) => {
                let id = creation.worker_id;
                if let Err(error) = creator.call1(&JsValue::NULL, &JsValue::from(creation)) {
                    worker_creation_failed(id, format!("{error:?}"));
                }
            }
            WorkerOperation::Terminate(termination) => {
                let _ = terminator.call1(&JsValue::NULL, &JsValue::from(termination));
            }
        }
    }
}

#[wasm_bindgen]
#[derive(Clone)]
pub struct WebWorkerOptions {
    #[wasm_bindgen(getter_with_clone)]
    pub filename: String,
    #[wasm_bindgen(getter_with_clone)]
    pub cwd: String,
}

impl From<&WorkerOptions> for WebWorkerOptions {
    fn from(options: &WorkerOptions) -> Self {
        Self {
            filename: options.filename.to_string(),
            cwd: options.cwd.to_string(),
        }
    }
}

#[wasm_bindgen]
pub struct WebWorkerCreation {
    #[wasm_bindgen(js_name = "workerId")]
    pub worker_id: u32,
    #[wasm_bindgen(getter_with_clone)]
    pub options: WebWorkerOptions,
}

#[wasm_bindgen]
pub struct WebWorkerTermination {
    #[wasm_bindgen(getter_with_clone)]
    pub options: WebWorkerOptions,
    #[wasm_bindgen(js_name = "workerId")]
    pub worker_id: u32,
}

pub(super) async fn create_worker(options: Arc<WorkerOptions>) -> anyhow::Result<WorkerId> {
    let options_js = options.as_ref().into();
    let channels = &WORKER_POOL_OPERATION.worker_channels;
    let waiter = channels.register_creation(&PENDING_CREATIONS, options)?;
    let id = waiter.id();
    let creation = WebWorkerCreation {
        worker_id: id.0,
        options: options_js,
    };
    if WORKER_CHANNEL
        .0
        .send(WorkerOperation::Create(creation))
        .is_err()
    {
        channels.rollback_creation(&PENDING_CREATIONS, id);
        anyhow::bail!("Worker scheduler closed");
    }
    let result = waiter.wait().await;
    if result.is_err() {
        channels.close(id);
    }
    result
}

pub(super) fn terminate_worker_thread(options: Arc<WorkerOptions>, worker_id: WorkerId) {
    let worker_id = worker_id.0;
    let options_js = options.as_ref().into();

    let termination = WebWorkerTermination {
        options: options_js,
        worker_id,
    };

    let sender = &WORKER_CHANNEL.0;
    let _ = sender.send(WorkerOperation::Terminate(termination));
}

#[wasm_bindgen]
pub struct WasmTaskMessage {
    #[wasm_bindgen(js_name = "taskId")]
    pub task_id: u32,
    data: js_sys::Uint8Array,
}

#[wasm_bindgen]
impl WasmTaskMessage {
    #[wasm_bindgen(getter)]
    pub fn data(&self) -> js_sys::Uint8Array {
        self.data.clone()
    }
}

impl From<TaskMessage> for WasmTaskMessage {
    fn from(msg: TaskMessage) -> Self {
        Self {
            task_id: msg.task_id.0,
            data: js_sys::Uint8Array::from(&msg.data[..]),
        }
    }
}

#[wasm_bindgen(js_name = "recvTaskMessageInWorker")]
pub async fn recv_task_message_in_worker(worker_id: u32) -> Option<WasmTaskMessage> {
    let (task_id, data) = WORKER_POOL_OPERATION
        .worker_channels
        .recv(WorkerId(worker_id))
        .await?;
    Some(TaskMessage { task_id, data }.into())
}

#[wasm_bindgen(js_name = "sendTaskMessage")]
pub async fn send_task_message(message: JsValue) -> Result<(), JsError> {
    let task_id = js_sys::Reflect::get(&message, &"taskId".into())
        .map_err(|_| JsError::new("Failed to get taskId"))?
        .as_f64()
        .ok_or_else(|| JsError::new("taskId must be a number"))? as u32;

    let data_js = js_sys::Reflect::get(&message, &"data".into())
        .map_err(|_| JsError::new("Failed to get data"))?;

    let data = Bytes::from(js_sys::Uint8Array::new(&data_js).to_vec());

    WORKER_POOL_OPERATION.send_task_message(TaskMessage {
        task_id: TaskId(task_id),
        data,
    });
    Ok(())
}
