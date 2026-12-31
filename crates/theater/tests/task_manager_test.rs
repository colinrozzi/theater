//! Drives the `task-manager` test actor: a `PackInstance` whose state is a list
//! of records, kept inside the module between calls.
//!
//! - `init` starts with no tasks
//! - `add-task` returns ids counting from 0
//! - `complete-task` marks one task, and answers whether there was one
//! - `list-tasks` returns every task as a record

use std::sync::Arc;

use theater::actor::handle::ActorHandle;
use theater::actor::store::ActorStore;
use theater::chain::StateChain;
use theater::id::TheaterId;
use theater::messages::TheaterCommand;
use theater::pack_bridge::{
    decode_value, plain_host_fn, CachingPackRuntime, GraphValue, HostImports, PackInstance, Value,
    WasmEngine,
};
use tokio::sync::mpsc;
use tokio::sync::RwLock as SyncRwLock;
use tracing::info;

/// The actor's `task` record, as it crosses the boundary.
#[derive(Debug, PartialEq, GraphValue)]
#[graph(crate = "packr_abi")]
struct Task {
    id: i32,
    title: String,
    completed: bool,
}

fn task(id: i32, title: &str, completed: bool) -> Task {
    Task {
        id,
        title: title.to_string(),
        completed,
    }
}

/// A `task-manager` instance with its own store, chain and host `log`.
async fn task_manager() -> PackInstance {
    let wasm_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../test-actors/task-manager/target/wasm32-unknown-unknown/release/task_manager.wasm"
    );
    let wasm = std::fs::read(wasm_path).unwrap_or_else(|e| {
        panic!(
            "Failed to read task-manager WASM from {wasm_path}: {e}. Build it first: \
             cd test-actors/task-manager && cargo build --release --target wasm32-unknown-unknown"
        )
    });

    let actor_id = TheaterId::generate();
    let (theater_tx, _theater_rx) = mpsc::unbounded_channel::<TheaterCommand>();
    let (operation_tx, _operation_rx) = mpsc::channel(10);
    let (info_tx, _info_rx) = mpsc::channel(10);
    let (control_tx, _control_rx) = mpsc::channel(10);
    let chain = Arc::new(SyncRwLock::new(StateChain::new(actor_id)));
    let handle = ActorHandle::new(operation_tx, info_tx, control_tx);
    let store = ActorStore::new(actor_id, theater_tx, handle, chain);

    let mut imports = HostImports::new();
    imports.define(
        "theater:simple/self",
        "log",
        plain_host_fn(|input: Value| async move {
            info!("[ACTOR LOG] {input}");
            Value::Tuple(vec![])
        }),
    );

    let runtime = CachingPackRuntime::new();
    let wasm = Arc::new(wasm);
    let (module, _) = runtime.compile_cached(&wasm).await.expect("compile");
    let instance = runtime
        .engine()
        .instantiate(&module, imports)
        .await
        .expect("instantiate");
    PackInstance::new("task-manager", instance, store, wasm)
}

/// Call an export that must succeed, and decode its answer.
async fn call(actor: &mut PackInstance, function: &str, params: Vec<Value>) -> Value {
    let bytes = actor
        .call_function_with_value(function, Value::Tuple(params))
        .await
        .unwrap_or_else(|e| panic!("{function} failed: {e:#}"));
    decode_value(&bytes).unwrap_or_else(|e| panic!("{function}'s answer: {e:#}"))
}

async fn add(actor: &mut PackInstance, title: &str) -> Value {
    let title = Value::String(title.to_string());
    call(actor, "theater:simple/task-manager.add-task", vec![title]).await
}

async fn complete(actor: &mut PackInstance, id: i32) -> Value {
    let id = Value::S32(id);
    call(actor, "theater:simple/task-manager.complete-task", vec![id]).await
}

async fn list(actor: &mut PackInstance) -> Vec<Task> {
    match call(actor, "theater:simple/task-manager.list-tasks", vec![]).await {
        Value::List { items, .. } => items
            .into_iter()
            .map(|item| Task::try_from(item).expect("a task record"))
            .collect(),
        other => panic!("list-tasks should answer a list, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_task_manager() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    let mut actor = task_manager().await;

    actor
        .call_function_with_value("theater:simple/actor.init", Value::Tuple(vec![]))
        .await
        .expect("init");
    assert_eq!(list(&mut actor).await, vec![]);

    assert_eq!(add(&mut actor, "Buy groceries").await, Value::S32(0));
    assert_eq!(add(&mut actor, "Walk the dog").await, Value::S32(1));
    assert_eq!(add(&mut actor, "Write code").await, Value::S32(2));

    assert_eq!(complete(&mut actor, 1).await, Value::Bool(true));
    assert_eq!(
        complete(&mut actor, 99).await,
        Value::Bool(false),
        "there is no task 99"
    );

    assert_eq!(
        list(&mut actor).await,
        vec![
            task(0, "Buy groceries", false),
            task(1, "Walk the dog", true),
            task(2, "Write code", false),
        ]
    );
}
