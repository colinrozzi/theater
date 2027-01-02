//! `GetActorGrants` (0353): what an actor runs with, read from the runtime.
//! A host-started actor gets the host's handlers and root narrowed by its
//! manifest's policy; a child it spawns starts from that set and its own
//! policy narrows it further. A policy no handler enforces is refused.
//!
//! Spawns the plain `state-test` actor, so it needs that built to wasm32 and
//! runs in CI (locally: `cd test-actors/state-test && cargo build --release
//! --target wasm32-unknown-unknown`).

use std::sync::Arc;
use std::time::Duration;

use theater::config::actor_manifest::{HandlerConfig, ManifestConfig};
use theater::config::inheritance::{HandlerInheritance, HandlerPermissionPolicy};
use theater::config::permissions::{
    EnvironmentPermissions, HandlerPermission, RandomPermissions, RuntimePermissions,
};
use theater::handler::HandlerRegistry;
use theater::id::TheaterId;
use theater::messages::{default_init_state, ActorGrants, TheaterCommand};
use theater::utils::ResourceCache;
use theater::SpawnError;
use theater_handler_message_server::{MessageRouter, MessageServerHandler};
use theater_handler_self::{SelfHandler, SelfHostConfig};
use theater_handler_store::{StoreHandler, StoreHandlerConfig};
use theater_handler_timer::{TimerHandler, TimerHandlerConfig};
use tokio::sync::{mpsc, oneshot};

const OP_TIMEOUT: Duration = Duration::from_secs(10);

fn wasm() -> Vec<u8> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../test-actors/state-test/target/wasm32-unknown-unknown/release/state_test_actor.wasm"
    );
    std::fs::read(path).unwrap_or_else(|e| {
        panic!(
            "read {path}: {e}. Build it: \
             cd test-actors/state-test && cargo build --release --target wasm32-unknown-unknown"
        )
    })
}

fn start_runtime(store: &std::path::Path) -> mpsc::UnboundedSender<TheaterCommand> {
    let (theater_tx, theater_rx) = mpsc::unbounded_channel::<TheaterCommand>();
    let tx_for_runtime = theater_tx.clone();
    let mut registry = HandlerRegistry::new();
    registry.register(SelfHandler::new(
        SelfHostConfig {},
        theater_tx.clone(),
        None,
    ));
    registry.register(StoreHandler::new(
        StoreHandlerConfig {
            base_path: Some(store.to_path_buf()),
            store_id: None,
        },
        None,
    ));
    registry.register(TimerHandler::new(TimerHandlerConfig::default()));
    registry.register(MessageServerHandler::new(None, MessageRouter::new()));
    tokio::spawn(async move {
        let mut runtime = theater::theater_runtime::TheaterRuntime::new(
            tx_for_runtime,
            theater_rx,
            registry,
            Arc::new(ResourceCache::new()),
            theater_native::TokioSpawn,
        )
        .await
        .expect("create runtime");
        runtime.run().await
    });
    theater_tx
}

fn manifest(name: &str, policy: HandlerPermissionPolicy) -> ManifestConfig {
    ManifestConfig {
        name: name.to_string(),
        version: "0.1.0".to_string(),
        package: String::new(),
        description: None,
        long_description: None,
        initial_state: None,
        static_package: false,
        permission_policy: policy,
        handlers: vec![HandlerConfig::unit("self")],
    }
}

async fn spawn(
    theater_tx: &mpsc::UnboundedSender<TheaterCommand>,
    manifest: ManifestConfig,
    parent: Option<TheaterId>,
) -> Result<TheaterId, SpawnError> {
    let (tx, rx) = oneshot::channel();
    theater_tx
        .send(TheaterCommand::SpawnActor {
            actor_id: None,
            wait: true,
            wasm_bytes: wasm(),
            name: Some(manifest.name.clone()),
            manifest: Some(manifest),
            init_state: default_init_state(),
            response_tx: tx,
            subscription_tx: None,
            parent_id: parent,
        })
        .expect("send SpawnActor");
    tokio::time::timeout(OP_TIMEOUT, rx)
        .await
        .expect("spawn timed out")
        .expect("spawn channel closed")
}

async fn grants(
    theater_tx: &mpsc::UnboundedSender<TheaterCommand>,
    id: TheaterId,
) -> Option<ActorGrants> {
    let (tx, rx) = oneshot::channel();
    theater_tx
        .send(TheaterCommand::GetActorGrants {
            actor_id: id,
            response_tx: tx,
        })
        .expect("send GetActorGrants");
    tokio::time::timeout(OP_TIMEOUT, rx)
        .await
        .expect("grants timed out")
        .expect("grants channel closed")
}

#[tokio::test]
async fn grants_are_the_running_handlers_and_the_narrowed_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let theater_tx = start_runtime(dir.path());
    let random = RandomPermissions {
        max_bytes: 8,
        max_int: 100,
        allow_crypto_secure: true,
    };

    // host-started: root, less store and message_server, random narrowed,
    // and the runtime it needs to spawn
    let parent_policy = HandlerPermissionPolicy {
        store: HandlerInheritance::Disallow,
        message_server: HandlerInheritance::Disallow,
        random: HandlerInheritance::Restrict(random.clone()),
        runtime: HandlerInheritance::Restrict(RuntimePermissions {
            inspect: false,
            mutate: false,
            children: true,
            built_in_only: false,
        }),
        ..Default::default()
    };
    let parent = spawn(&theater_tx, manifest("parent", parent_policy), None)
        .await
        .expect("parent spawns");
    let got = grants(&theater_tx, parent)
        .await
        .expect("parent is running");
    assert_eq!(got.handlers, ["self", "store", "timer", "message-server"]);
    let root = HandlerPermission::root();
    let parent_want = HandlerPermission {
        store: None,
        message_server: None,
        random: Some(random.clone()),
        runtime: Some(RuntimePermissions {
            inspect: false,
            mutate: false,
            children: true,
            built_in_only: false,
        }),
        ..root.clone()
    };
    assert_eq!(got.permissions, parent_want);

    // its child: the parent's set, less the file system; the store it may not
    // get back by inheriting
    let child_policy = HandlerPermissionPolicy {
        file_system: HandlerInheritance::Disallow,
        ..Default::default()
    };
    let child = spawn(&theater_tx, manifest("child", child_policy), Some(parent))
        .await
        .expect("child spawns");
    let got = grants(&theater_tx, child).await.expect("child is running");
    assert_eq!(got.handlers, ["self", "store", "timer", "message-server"]);
    assert_eq!(
        got.permissions,
        HandlerPermission {
            file_system: None,
            runtime: None,
            ..parent_want
        }
    );

    // the JSON the runtime handler's get-actor-grants returns names every policy
    let json: serde_json::Value = serde_json::to_value(&got).unwrap();
    assert!(json["permissions"]["store"].is_null(), "{json}");
    assert_eq!(json["permissions"]["random"]["max_bytes"], 8, "{json}");

    // an actor that isn't running has none
    assert!(grants(&theater_tx, TheaterId::generate()).await.is_none());
}

#[tokio::test]
async fn a_restrict_no_handler_enforces_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let theater_tx = start_runtime(dir.path());
    let policy = HandlerPermissionPolicy {
        environment: HandlerInheritance::Restrict(EnvironmentPermissions {
            allowed_vars: Some(vec!["HOME".into()]),
            denied_vars: None,
            allow_list_all: false,
            allowed_prefixes: None,
        }),
        ..Default::default()
    };
    match spawn(&theater_tx, manifest("env", policy), None).await {
        Ok(id) => panic!("a restrict on environment should be refused, got {id}"),
        Err(e) => assert!(
            e.to_string().contains("permission_policy.environment"),
            "{e}"
        ),
    }
    // a disallow on it is fine: nothing grants it either way
    let policy = HandlerPermissionPolicy {
        environment: HandlerInheritance::Disallow,
        http_framework: HandlerInheritance::Disallow,
        ..Default::default()
    };
    spawn(&theater_tx, manifest("env-disallowed", policy), None)
        .await
        .expect("a disallow spawns");
}
