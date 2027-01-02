//! An actor held to built-in packages (`RuntimePermissions::built_in_only`)
//! spawns the host's built-ins by name, and nothing else: a package named by
//! its file is refused, though the file is there.
//!
//! The spawner is `supervisor-replay-test`, which spawns the manifest it's sent
//! (`spawn:<manifest>`); the children are `state-test`, served built in as
//! `state` and also on disk.

use std::sync::Arc;
use std::time::Duration;

use theater::config::actor_manifest::{HandlerConfig, ManifestConfig};
use theater::config::inheritance::{HandlerInheritance, HandlerPermissionPolicy};
use theater::config::permissions::RuntimePermissions;
use theater::handler::HandlerRegistry;
use theater::id::TheaterId;
use theater::messages::{default_init_state, TheaterCommand};
use theater::pack_bridge::{Value, ValueType};
use theater::utils::ResourceCache;
use theater_handler_lifecycle::LifecycleHandler;
use theater_handler_message_server::{MessageRouter, MessageServerHandler};
use theater_handler_runtime::{RuntimeHandler, RuntimeHostConfig};
use theater_handler_self::{SelfHandler, SelfHostConfig};
use tokio::sync::{mpsc, oneshot};

const TIMEOUT: Duration = Duration::from_secs(10);

fn wasm_path(dir: &str, file: &str) -> String {
    format!(
        "{}/../../test-actors/{dir}/target/wasm32-unknown-unknown/release/{file}",
        env!("CARGO_MANIFEST_DIR")
    )
}

fn read(dir: &str, file: &str) -> Vec<u8> {
    let path = wasm_path(dir, file);
    std::fs::read(&path).unwrap_or_else(|e| {
        panic!("read {path}: {e}. Build it: cd test-actors/{dir} && cargo build --release --target wasm32-unknown-unknown")
    })
}

fn start_runtime(state_wasm: Vec<u8>) -> mpsc::UnboundedSender<TheaterCommand> {
    let (tx, rx) = mpsc::unbounded_channel::<TheaterCommand>();
    let mut registry = HandlerRegistry::new();
    registry.register(SelfHandler::new(SelfHostConfig {}, tx.clone(), None));
    registry.register(LifecycleHandler::new(tx.clone()));
    registry.register(
        RuntimeHandler::new(RuntimeHostConfig {}, None)
            .with_built_in("state", Arc::new(state_wasm)),
    );
    registry.register(MessageServerHandler::new(None, MessageRouter::new()));
    let tx_rt = tx.clone();
    tokio::spawn(async move {
        let mut rt = theater::theater_runtime::TheaterRuntime::new(
            tx_rt,
            rx,
            registry,
            Arc::new(ResourceCache::new()),
            theater_native::TokioSpawn,
        )
        .await
        .expect("create runtime");
        rt.run().await
    });
    tx
}

/// The spawner, its runtime grant narrowed to `runtime`
async fn spawner(
    tx: &mpsc::UnboundedSender<TheaterCommand>,
    runtime: RuntimePermissions,
) -> TheaterId {
    let manifest = ManifestConfig {
        name: "spawner".to_string(),
        version: "0.1.0".to_string(),
        package: String::new(),
        description: None,
        long_description: None,
        initial_state: None,
        static_package: false,
        permission_policy: HandlerPermissionPolicy {
            runtime: HandlerInheritance::Restrict(runtime),
            ..Default::default()
        },
        handlers: vec![
            HandlerConfig::unit("self"),
            HandlerConfig::unit("runtime"),
            HandlerConfig::unit("message-server"),
        ],
    };
    let (s_tx, s_rx) = oneshot::channel();
    tx.send(TheaterCommand::SpawnActor {
        actor_id: None,
        wait: true,
        wasm_bytes: read(
            "supervisor-replay-test",
            "supervisor_replay_test_actor.wasm",
        ),
        name: Some("spawner".to_string()),
        manifest: Some(manifest),
        init_state: default_init_state(),
        response_tx: s_tx,
        subscription_tx: None,
        parent_id: None,
    })
    .unwrap();
    tokio::time::timeout(TIMEOUT, s_rx)
        .await
        .expect("spawn timed out")
        .unwrap()
        .expect("spawner spawned")
}

/// How many actors are running
async fn running(tx: &mpsc::UnboundedSender<TheaterCommand>) -> usize {
    let (r_tx, r_rx) = oneshot::channel();
    tx.send(TheaterCommand::GetActors { response_tx: r_tx })
        .unwrap();
    r_rx.await.unwrap().expect("actors").len()
}

/// Ask the spawner to spawn a child of `package`; answer whether a new actor started. (The
/// spawner logs the answer, but reads it in an older shape: so this counts actors instead.)
async fn ask(
    tx: &mpsc::UnboundedSender<TheaterCommand>,
    spawner: TheaterId,
    package: &str,
) -> bool {
    let before = running(tx).await;
    let (h_tx, h_rx) = oneshot::channel();
    tx.send(TheaterCommand::GetActorHandle {
        actor_id: spawner,
        response_tx: h_tx,
    })
    .unwrap();
    let handle = h_rx.await.unwrap().expect("spawner running");
    let msg = format!("spawn:inline:name = \"child\"\nversion = \"0.1.0\"\npackage = {package:?}\n[[handler]]\ntype = \"self\"\n");
    let bytes = Value::List {
        elem_type: ValueType::U8,
        items: msg.bytes().map(Value::U8).collect(),
    };
    tokio::time::timeout(
        TIMEOUT,
        handle.call_function(
            "theater:simple/message-server-client.handle-send".to_string(),
            Value::Tuple(vec![bytes]),
        ),
    )
    .await
    .expect("handle-send timed out")
    .expect("handle-send");
    running(tx).await > before
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_to_built_ins_a_file_is_refused_and_a_built_in_is_served() {
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("THEATER_HOME", home.path());
    let tx = start_runtime(read("state-test", "state_test_actor.wasm"));
    let file = wasm_path("state-test", "state_test_actor.wasm");

    // the control: free of built-ins, the file spawns
    let free = spawner(
        &tx,
        RuntimePermissions {
            children: true,
            ..Default::default()
        },
    )
    .await;
    assert!(
        ask(&tx, free, &file).await,
        "a spawner free of built-ins spawns a file"
    );

    let held = spawner(
        &tx,
        RuntimePermissions {
            children: true,
            built_in_only: true,
            ..Default::default()
        },
    )
    .await;
    assert!(
        !ask(&tx, held, &file).await,
        "held to built-ins, a file is refused"
    );
    assert!(ask(&tx, held, "state").await, "a built-in is served");
    assert!(
        !ask(&tx, held, &file).await,
        "and a file is still refused after"
    );
}
