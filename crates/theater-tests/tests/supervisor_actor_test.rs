//! Verifies the migrated actor-management test-actors against the runtime
//! control interface `theater:simple/runtime` (which absorbed the former
//! supervisor ops).
//!
//! Both actors declare `actor-info` + `runtime-error` in their `pack_types!`
//! metadata and import the actor-management ops (`list-actors` / `spawn` /
//! `stop-actor`). The host enforces an interface *subset hash* at setup, so if
//! those type declarations don't mirror the pact exactly, the actor compiles but
//! fails to instantiate ("Interface hash mismatch"). Spawning each actor under a
//! real `TheaterRuntime` with the runtime handler registered therefore proves
//! the migration is correct end-to-end: a successful spawn means setup +
//! interface-hash verification + `init` all passed.

use std::sync::Arc;
use std::time::Duration;

use theater::config::actor_manifest::{HandlerConfig, ManifestConfig};
use theater::config::inheritance::{HandlerInheritance, HandlerPermissionPolicy};
use theater::handler::HandlerRegistry;
use theater::messages::{default_init_state, SubscribeReply, TheaterCommand};
use theater::pack_bridge::{Value, ValueType};
use theater::utils::ResourceCache;
use theater_handler_lifecycle::LifecycleHandler;
use theater_handler_message_server::{MessageRouter, MessageServerHandler};
use theater_handler_runtime::{RuntimeHandler, RuntimeHostConfig};
use theater_handler_self::{SelfHandler, SelfHostConfig};
use theater_handler_store::{StoreHandler, StoreHandlerConfig};
use tokio::sync::{mpsc, oneshot};

const SPAWN_TIMEOUT: Duration = Duration::from_secs(10);

/// A handler registry with the full Theater handler stack. Handlers are
/// registered as templates with `None` permissions; the runtime clones each per
/// actor and threads the manifest's effective permissions in via
/// `set_permissions` at spawn time.
fn full_registry(theater_tx: mpsc::UnboundedSender<TheaterCommand>) -> HandlerRegistry {
    let mut registry = HandlerRegistry::new();
    registry.register(SelfHandler::new(
        SelfHostConfig {},
        theater_tx.clone(),
        None,
    ));
    registry.register(LifecycleHandler::new(theater_tx));
    registry.register(StoreHandler::new(StoreHandlerConfig::default(), None));
    registry.register(RuntimeHandler::new(RuntimeHostConfig {}, None));
    registry.register(MessageServerHandler::new(None, MessageRouter::new()));
    registry
}

/// A manifest that grants the runtime (control) capability. `runtime: Inherit`
/// takes the parent's grant, and a top-level spawn's parent is
/// `HandlerPermission::root()` (inspect + mutate) — so the actor gets full
/// runtime-control access.
fn granted_manifest(name: &str, wasm_path: &str, handlers: Vec<HandlerConfig>) -> ManifestConfig {
    ManifestConfig {
        name: name.to_string(),
        version: "0.1.0".to_string(),
        package: wasm_path.to_string(),
        description: None,
        long_description: None,
        initial_state: None,
        static_package: false,
        permission_policy: HandlerPermissionPolicy {
            runtime: HandlerInheritance::Inherit,
            ..Default::default()
        },
        handlers,
    }
}

/// Start a runtime on a background task and return its command sender.
fn start_runtime() -> mpsc::UnboundedSender<TheaterCommand> {
    let (theater_tx, theater_rx) = mpsc::unbounded_channel::<TheaterCommand>();
    let tx_for_runtime = theater_tx.clone();
    let registry = full_registry(theater_tx.clone());
    tokio::spawn(async move {
        let mut runtime = theater::theater_runtime::TheaterRuntime::new(
            tx_for_runtime,
            theater_rx,
            registry,
            Arc::new(ResourceCache::new()),
            theater_native::TokioSpawn,
        )
        .await
        .expect("Failed to create runtime");
        runtime.run().await
    });
    theater_tx
}

/// Spawn an actor (setup + init) and return the runtime's spawn result.
async fn spawn_actor(
    theater_tx: &mpsc::UnboundedSender<TheaterCommand>,
    name: &str,
    wasm_path: &str,
    manifest: ManifestConfig,
) -> std::result::Result<theater::id::TheaterId, theater::SpawnError> {
    let wasm_bytes = std::fs::read(wasm_path).unwrap_or_else(|e| {
        panic!(
            "Failed to read {} wasm at {}: {}. Build it: \
             cd test-actors/{} && cargo build --release --target wasm32-unknown-unknown",
            name, wasm_path, e, name
        )
    });

    let (spawn_tx, spawn_rx) = oneshot::channel();
    theater_tx
        .send(TheaterCommand::SpawnActor {
            actor_id: None,
            wait: true,
            wasm_bytes,
            name: Some(name.to_string()),
            manifest: Some(manifest),
            init_state: default_init_state(),
            response_tx: spawn_tx,
            subscription_tx: None,
            parent_id: None,
        })
        .expect("send SpawnActor");

    tokio::time::timeout(SPAWN_TIMEOUT, spawn_rx)
        .await
        .expect("spawn did not complete within timeout")
        .expect("spawn response channel closed")
}

fn wasm_path(actor_dir: &str, wasm_name: &str) -> String {
    format!(
        "{}/../../test-actors/{}/target/wasm32-unknown-unknown/release/{}",
        env!("CARGO_MANIFEST_DIR"),
        actor_dir,
        wasm_name
    )
}

/// multi-handler-test imports `theater:simple/runtime.list-actors` and calls
/// it from `init`. A successful spawn proves the `actor-info`/`runtime-error`
/// declarations hash-match the host's runtime interface.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_handler_actor_instantiates_against_reshaped_supervisor() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info,theater=debug")
        .try_init();
    let temp = tempfile::tempdir().expect("temp dir");
    std::env::set_var("THEATER_HOME", temp.path());

    let theater_tx = start_runtime();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let path = wasm_path("multi-handler-test", "multi_handler_test_actor.wasm");
    let manifest = granted_manifest(
        "multi-handler-test",
        &path,
        vec![
            HandlerConfig::unit("self"),
            HandlerConfig::new("store", StoreHandlerConfig::default()),
            HandlerConfig::unit("runtime"),
        ],
    );

    let result = spawn_actor(&theater_tx, "multi-handler-test", &path, manifest).await;
    assert!(
        result.is_ok(),
        "multi-handler-test failed to spawn (interface hash mismatch or init failure): {:?}",
        result.err()
    );
}

/// supervisor-replay-test imports `runtime.{spawn, list-actors, stop-actor}` and
/// exports `lifecycle-handlers.handle-actor-event`. A successful spawn proves
/// all four reshaped signatures hash-match the host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supervisor_replay_actor_instantiates_against_reshaped_supervisor() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info,theater=debug")
        .try_init();
    let temp = tempfile::tempdir().expect("temp dir");
    std::env::set_var("THEATER_HOME", temp.path());

    let theater_tx = start_runtime();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let path = wasm_path(
        "supervisor-replay-test",
        "supervisor_replay_test_actor.wasm",
    );
    let manifest = granted_manifest(
        "supervisor-replay-test",
        &path,
        vec![
            HandlerConfig::unit("self"),
            HandlerConfig::unit("runtime"),
            HandlerConfig::unit("message-server"),
        ],
    );

    let result = spawn_actor(&theater_tx, "supervisor-replay-test", &path, manifest).await;
    assert!(
        result.is_ok(),
        "supervisor-replay-test failed to spawn (interface hash mismatch or init failure): {:?}",
        result.err()
    );
}

/// Spawn a plain state-test actor with an explicit parent, to build a tree.
async fn spawn_with_parent(
    theater_tx: &mpsc::UnboundedSender<TheaterCommand>,
    wasm: Vec<u8>,
    name: &str,
    parent: Option<theater::id::TheaterId>,
) -> theater::id::TheaterId {
    let manifest = ManifestConfig {
        name: name.to_string(),
        version: "0.1.0".to_string(),
        package: String::new(),
        description: None,
        long_description: None,
        initial_state: None,
        static_package: false,
        permission_policy: HandlerPermissionPolicy::default(),
        handlers: vec![HandlerConfig::unit("self")],
    };
    let (tx, rx) = oneshot::channel();
    theater_tx
        .send(TheaterCommand::SpawnActor {
            actor_id: None,
            wait: true,
            wasm_bytes: wasm,
            name: Some(name.to_string()),
            manifest: Some(manifest),
            init_state: default_init_state(),
            response_tx: tx,
            subscription_tx: None,
            parent_id: parent,
        })
        .expect("send SpawnActor");
    tokio::time::timeout(SPAWN_TIMEOUT, rx)
        .await
        .expect("spawn timed out")
        .expect("spawn channel closed")
        .expect("spawn failed")
}

async fn stop_actor(
    theater_tx: &mpsc::UnboundedSender<TheaterCommand>,
    id: theater::id::TheaterId,
) {
    let (tx, rx) = oneshot::channel();
    theater_tx
        .send(TheaterCommand::StopActor {
            actor_id: id,
            response_tx: tx,
        })
        .expect("send StopActor");
    // StopActor deregisters the actor before it responds.
    let _ = tokio::time::timeout(SPAWN_TIMEOUT, rx)
        .await
        .expect("stop timed out");
}

/// Death ripples along lifecycle links, multiple levels deep, with no runtime
/// tree at all. Build a link chain `top -> mid -> leaf`: `mid` links `leaf`,
/// `top` links `mid` (each via the `lifecycle` handler). Stopping `leaf`
/// terminates `mid` (`PeerKilled`), whose terminal event in turn terminates
/// `top` — the emergent cascade, one hop per death, entirely handler-driven.
/// Teardown is asynchronous, so poll until every actor is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cascade_ripples_along_lifecycle_links() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    let temp = tempfile::tempdir().expect("temp dir");
    std::env::set_var("THEATER_HOME", temp.path());

    let theater_tx = start_runtime();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let leaf_wasm =
        std::fs::read(wasm_path("state-test", "state_test_actor.wasm")).expect("read leaf wasm");
    let link_wasm =
        std::fs::read(wasm_path("link-test", "link_test_actor.wasm")).expect("read link wasm");

    // leaf is a plain actor; mid links leaf; top links mid.
    let leaf = spawn_with_parent(&theater_tx, leaf_wasm, "c-leaf", None).await;
    let mid = spawn_with_init(&theater_tx, link_wasm.clone(), "c-mid", id_init_state(leaf)).await;
    let top = spawn_with_init(&theater_tx, link_wasm, "c-top", id_init_state(mid)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(is_alive(&theater_tx, mid).await, "mid alive after linking");
    assert!(is_alive(&theater_tx, top).await, "top alive after linking");

    // Stop the leaf. leaf dies -> mid is peer-killed -> mid's terminal event
    // peer-kills top. Poll until the whole chain has drained.
    stop_actor(&theater_tx, leaf).await;

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let alive = is_alive(&theater_tx, leaf).await
            || is_alive(&theater_tx, mid).await
            || is_alive(&theater_tx, top).await;
        if !alive {
            break;
        }
        if std::time::Instant::now() > deadline {
            panic!(
                "cascade did not ripple the full link chain: leaf={} mid={} top={}",
                is_alive(&theater_tx, leaf).await,
                is_alive(&theater_tx, mid).await,
                is_alive(&theater_tx, top).await,
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// An `option<list<u8>>` init state carrying an actor id as a utf-8 string.
fn id_init_state(id: theater::id::TheaterId) -> Value {
    str_init_state(&id.to_string())
}

/// An `option<list<u8>>` init state carrying `s` as utf-8.
fn str_init_state(s: &str) -> Value {
    Value::Option {
        inner_type: ValueType::List(Box::new(ValueType::U8)),
        value: Some(Box::new(Value::List {
            elem_type: ValueType::U8,
            items: s.bytes().map(Value::U8).collect(),
        })),
    }
}

/// Spawn an actor with an explicit init state (no parent).
async fn spawn_with_init(
    theater_tx: &mpsc::UnboundedSender<TheaterCommand>,
    wasm: Vec<u8>,
    name: &str,
    init_state: Value,
) -> theater::id::TheaterId {
    let manifest = ManifestConfig {
        name: name.to_string(),
        version: "0.1.0".to_string(),
        package: String::new(),
        description: None,
        long_description: None,
        initial_state: None,
        static_package: false,
        permission_policy: HandlerPermissionPolicy::default(),
        handlers: vec![HandlerConfig::unit("self")],
    };
    let (tx, rx) = oneshot::channel();
    theater_tx
        .send(TheaterCommand::SpawnActor {
            actor_id: None,
            wait: true,
            wasm_bytes: wasm,
            name: Some(name.to_string()),
            manifest: Some(manifest),
            init_state,
            response_tx: tx,
            subscription_tx: None,
            parent_id: None,
        })
        .expect("send SpawnActor");
    tokio::time::timeout(SPAWN_TIMEOUT, rx)
        .await
        .expect("spawn timed out")
        .expect("spawn channel closed")
        .expect("spawn failed")
}

/// Read the monitor-test actor's `received` state field (its record of the last
/// event delivered to `handle-actor-event`).
async fn monitor_received(
    theater_tx: &mpsc::UnboundedSender<TheaterCommand>,
    actor: theater::id::TheaterId,
) -> Option<String> {
    match monitor_field(theater_tx, actor, "received").await? {
        Value::String(s) => Some(s),
        _ => None,
    }
}

/// Read the monitor-test actor's `count` state field (how many events were
/// delivered to `handle-actor-event`).
async fn monitor_count(
    theater_tx: &mpsc::UnboundedSender<TheaterCommand>,
    actor: theater::id::TheaterId,
) -> Option<u32> {
    match monitor_field(theater_tx, actor, "count").await? {
        Value::U32(n) => Some(n),
        _ => None,
    }
}

async fn monitor_field(
    theater_tx: &mpsc::UnboundedSender<TheaterCommand>,
    actor: theater::id::TheaterId,
    field: &str,
) -> Option<Value> {
    let (tx, rx) = oneshot::channel();
    theater_tx
        .send(TheaterCommand::GetActorState {
            actor_id: actor,
            response_tx: tx,
        })
        .ok()?;
    let state = rx.await.ok()?.ok()?;
    match state {
        Value::Record { fields, .. } => fields
            .into_iter()
            .find_map(|(n, v)| (n == field).then_some(v)),
        _ => None,
    }
}

/// Is `id` still a live actor?
async fn is_alive(
    theater_tx: &mpsc::UnboundedSender<TheaterCommand>,
    id: theater::id::TheaterId,
) -> bool {
    let (tx, rx) = oneshot::channel();
    // If the runtime is gone (it exits once no actors remain), nothing is alive.
    if theater_tx
        .send(TheaterCommand::GetActors { response_tx: tx })
        .is_err()
    {
        return false;
    }
    match rx.await {
        Ok(Ok(actors)) => actors.iter().any(|(aid, _, _)| *aid == id),
        _ => false,
    }
}

/// End-to-end proof of `link` (StopSelf / fate): a linking actor is stopped
/// (cause `PeerKilled`) when the actor it linked terminates — matched and
/// triggered entirely in the lifecycle handler.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn link_peer_killed_stops_the_linking_actor() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    let temp = tempfile::tempdir().expect("temp dir");
    std::env::set_var("THEATER_HOME", temp.path());

    let theater_tx = start_runtime();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let subject_wasm =
        std::fs::read(wasm_path("state-test", "state_test_actor.wasm")).expect("read subject wasm");
    let subject = spawn_with_parent(&theater_tx, subject_wasm, "l-subject", None).await;

    let linker_wasm =
        std::fs::read(wasm_path("link-test", "link_test_actor.wasm")).expect("read link wasm");
    let linker =
        spawn_with_init(&theater_tx, linker_wasm, "l-linker", id_init_state(subject)).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        is_alive(&theater_tx, linker).await,
        "linker alive after spawn"
    );

    // Stop the subject → its terminal event → the linker's handler matches its
    // link → PeerTerminated(linker) → the runtime stops the linker.
    stop_actor(&theater_tx, subject).await;

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if !is_alive(&theater_tx, linker).await {
            break;
        }
        if std::time::Instant::now() > deadline {
            panic!("linker was not peer-killed when its linked subject died");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// End-to-end proof of `monitor` (DeliverToWasm): a monitor actor watches a
/// subject, the subject terminates, and the terminal event is delivered to the
/// monitor's `handle-actor-event` export — event goes chain → lifecycle
/// handler (host-side filter) → wasm, with the runtime not in the path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monitor_delivers_lifecycle_events_to_wasm() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    let temp = tempfile::tempdir().expect("temp dir");
    std::env::set_var("THEATER_HOME", temp.path());

    let theater_tx = start_runtime();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Subject: a plain state-test actor.
    let subject_wasm =
        std::fs::read(wasm_path("state-test", "state_test_actor.wasm")).expect("read subject wasm");
    let subject = spawn_with_parent(&theater_tx, subject_wasm, "m-subject", None).await;

    // Monitor: handed the subject id as init state; it calls monitor(subject).
    let monitor_wasm = std::fs::read(wasm_path("monitor-test", "monitor_test_actor.wasm"))
        .expect("read monitor wasm");
    let monitor = spawn_with_init(
        &theater_tx,
        monitor_wasm,
        "m-monitor",
        id_init_state(subject),
    )
    .await;
    // Give the monitor a moment to register its subscription.
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Stop the subject -> it terminates -> the terminal event is delivered to
    // the monitor's handle-actor-event.
    stop_actor(&theater_tx, subject).await;

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if monitor_received(&theater_tx, monitor).await.as_deref() == Some("terminated") {
            break;
        }
        if std::time::Instant::now() > deadline {
            panic!(
                "monitor never received the terminated event; state = {:?}",
                monitor_received(&theater_tx, monitor).await
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// End-to-end proof that `monitor-filtered(subject, any)` delivers a subject's
/// `wasm` (function-call) events — NOT only lifecycle terminals (a bare
/// `monitor` is terminal-only). This is the exact scenario wisp-dev
/// reported as "rpc.call is chain-silent": a function invocation on the subject
/// goes through its operation loop (`CallFunctionPack` -> `execute_call_pack`),
/// which records `WasmCall` + `WasmResult` on the subject's chain; those
/// broadcast to the subject's subscribers, so a monitor sees them. The subject
/// is NOT stopped here, so a delivered event can only be the wasm event.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monitor_delivers_wasm_call_events_to_wasm() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    let temp = tempfile::tempdir().expect("temp dir");
    std::env::set_var("THEATER_HOME", temp.path());

    let theater_tx = start_runtime();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Subject: a state-test actor with a callable `increment` export.
    let subject_wasm =
        std::fs::read(wasm_path("state-test", "state_test_actor.wasm")).expect("read subject wasm");
    let subject = spawn_with_parent(&theater_tx, subject_wasm, "w-subject", None).await;

    // Monitor: handed `all:<subject id>`; on init it calls
    // monitor-filtered(subject, any), the whole chain.
    let monitor_wasm = std::fs::read(wasm_path("monitor-test", "monitor_test_actor.wasm"))
        .expect("read monitor wasm");
    let monitor = spawn_with_init(
        &theater_tx,
        monitor_wasm,
        "w-monitor",
        str_init_state(&format!("all:{subject}")),
    )
    .await;
    // Let the subscription register on the subject's chain.
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Drive the subject via call_function (operation loop -> execute_call_pack),
    // recording WasmCall + WasmResult on the SUBJECT's chain. Subject stays alive.
    let (htx, hrx) = oneshot::channel();
    theater_tx
        .send(TheaterCommand::GetActorHandle {
            actor_id: subject,
            response_tx: htx,
        })
        .expect("send GetActorHandle");
    let handle = hrx
        .await
        .expect("handle channel closed")
        .expect("subject actor handle");
    handle
        .call_function(
            "theater:simple/state-test.increment".to_string(),
            Value::Tuple(vec![]),
        )
        .await
        .expect("increment call failed");

    // The monitor records the event-type of the last delivered event; a wasm
    // function call is recorded with event_type "wasm".
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if monitor_received(&theater_tx, monitor).await.as_deref() == Some("wasm") {
            break;
        }
        if std::time::Instant::now() > deadline {
            panic!(
                "monitor never received a wasm event from the subject's function call; \
                 state = {:?} (expected \"wasm\")",
                monitor_received(&theater_tx, monitor).await
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Get an actor's handle, to call its exports directly.
async fn actor_handle(
    theater_tx: &mpsc::UnboundedSender<TheaterCommand>,
    actor: theater::id::TheaterId,
) -> theater::actor::handle::ActorHandle {
    let (tx, rx) = oneshot::channel();
    theater_tx
        .send(TheaterCommand::GetActorHandle {
            actor_id: actor,
            response_tx: tx,
        })
        .expect("send GetActorHandle");
    rx.await
        .expect("handle channel closed")
        .expect("actor handle")
}

/// A bare `monitor` is terminal-only (ticket 0053 T3): a busy subject causes no
/// deliveries while it lives, and exactly one when it dies.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_monitor_is_terminal_only() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    let temp = tempfile::tempdir().expect("temp dir");
    std::env::set_var("THEATER_HOME", temp.path());

    let theater_tx = start_runtime();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let subject_wasm =
        std::fs::read(wasm_path("state-test", "state_test_actor.wasm")).expect("read subject wasm");
    let subject = spawn_with_parent(&theater_tx, subject_wasm, "q-subject", None).await;
    let monitor_wasm = std::fs::read(wasm_path("monitor-test", "monitor_test_actor.wasm"))
        .expect("read monitor wasm");
    let monitor = spawn_with_init(
        &theater_tx,
        monitor_wasm,
        "q-monitor",
        id_init_state(subject),
    )
    .await;

    let handle = actor_handle(&theater_tx, subject).await;
    for _ in 0..1000 {
        handle
            .call_function(
                "theater:simple/state-test.increment".to_string(),
                Value::Tuple(vec![]),
            )
            .await
            .expect("increment call failed");
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(monitor_count(&theater_tx, monitor).await, Some(0));

    stop_actor(&theater_tx, subject).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while monitor_received(&theater_tx, monitor).await.as_deref() != Some("terminated") {
        assert!(
            std::time::Instant::now() < deadline,
            "monitor never received the terminated event"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(monitor_count(&theater_tx, monitor).await, Some(1));
}

/// Two actors that monitor each other with a bare `monitor` stay responsive
/// (ticket 0053 T3). With a whole-chain monitor, each delivery emitted events
/// that were delivered back, until both channels filled and both handlers
/// waited on each other (theater#235 §1.2).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mutual_plain_monitors_stay_responsive() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    let temp = tempfile::tempdir().expect("temp dir");
    std::env::set_var("THEATER_HOME", temp.path());

    let theater_tx = start_runtime();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let monitor_wasm = std::fs::read(wasm_path("monitor-test", "monitor_test_actor.wasm"))
        .expect("read monitor wasm");
    let no_subject = Value::Option {
        inner_type: ValueType::List(Box::new(ValueType::U8)),
        value: None,
    };
    let a = spawn_with_init(&theater_tx, monitor_wasm.clone(), "x-a", no_subject.clone()).await;
    let b = spawn_with_init(&theater_tx, monitor_wasm, "x-b", no_subject).await;
    let ha = actor_handle(&theater_tx, a).await;
    let hb = actor_handle(&theater_tx, b).await;
    let watch = "theater:simple/monitor-test.watch".to_string();
    ha.call_function(
        watch.clone(),
        Value::Tuple(vec![Value::String(b.to_string())]),
    )
    .await
    .expect("a watches b");
    hb.call_function(watch, Value::Tuple(vec![Value::String(a.to_string())]))
        .await
        .expect("b watches a");

    // Every call into `a` adds events to its chain; none may reach `b`.
    for _ in 0..200 {
        tokio::time::timeout(
            Duration::from_secs(5),
            ha.call_function(
                "theater:simple/actor.get-state".to_string(),
                Value::Tuple(vec![]),
            ),
        )
        .await
        .expect("a stopped answering")
        .expect("call into a failed");
    }
    let count = |id| {
        let tx = theater_tx.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(5), monitor_count(&tx, id))
                .await
                .expect("stopped answering")
        }
    };
    assert_eq!(count(a).await, Some(0));
    assert_eq!(count(b).await, Some(0));
}

/// Send `SubscribeToActor` with a reply channel and return the receiver for
/// the reply (not yet awaited, so a test can queue commands back to back).
fn subscribe(
    theater_tx: &mpsc::UnboundedSender<TheaterCommand>,
    actor_id: theater::id::TheaterId,
    event_tx: mpsc::Sender<(theater::id::TheaterId, theater::chain::ChainEvent)>,
) -> oneshot::Receiver<SubscribeReply> {
    let (tx, rx) = oneshot::channel();
    theater_tx
        .send(TheaterCommand::SubscribeToActor {
            actor_id,
            event_tx,
            response_tx: Some(tx),
        })
        .expect("send SubscribeToActor");
    rx
}

/// `SubscribeToActor` says whether the subscription took (ticket 0053 T1):
/// an unknown id is `NoSuchActor`; a live actor is `Subscribed`, and its
/// terminal event then arrives exactly once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_to_actor_replies_and_delivers_one_terminal() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    let temp = tempfile::tempdir().expect("temp dir");
    std::env::set_var("THEATER_HOME", temp.path());

    let theater_tx = start_runtime();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (event_tx, mut event_rx) = mpsc::channel(1024);
    let reply = subscribe(
        &theater_tx,
        theater::id::TheaterId::generate(),
        event_tx.clone(),
    );
    assert_eq!(reply.await.expect("reply"), SubscribeReply::NoSuchActor);

    let subject_wasm =
        std::fs::read(wasm_path("state-test", "state_test_actor.wasm")).expect("read subject wasm");
    let subject = spawn_with_parent(&theater_tx, subject_wasm, "s-subject", None).await;
    let reply = subscribe(&theater_tx, subject, event_tx);
    assert_eq!(reply.await.expect("reply"), SubscribeReply::Subscribed);

    stop_actor(&theater_tx, subject).await;

    // The chain is dropped when the actor is finalized, which closes the
    // channel; count the terminal events seen until then.
    let terminated = theater::subscription::any_termination();
    let mut terminals = 0;
    loop {
        match tokio::time::timeout(Duration::from_secs(10), event_rx.recv()).await {
            Ok(Some((_, event))) => {
                if let Some(payload) = theater::events::decode_chain_event_payload(&event.data) {
                    if terminated.matches(&Value::from(payload)) {
                        terminals += 1;
                    }
                }
            }
            Ok(None) => break,
            Err(_) => panic!("subscriber channel did not close after the stop"),
        }
    }
    assert_eq!(terminals, 1, "exactly one terminal event");
}

/// A subscription that arrives after the stop decision is refused with the
/// cause, instead of being added to a chain whose terminal was already sent.
///
/// "During teardown" is a window that the actor closes. Once it reports that it
/// is torn down, the runtime forgets it, so the answer is `NoSuchActor`, and
/// exits if it was the last actor. So the subscribe must be queued before the
/// runtime starts on the stop. On a current-thread runtime it always is: nothing
/// else runs until this test awaits. With more threads, the runtime could finish
/// the whole teardown between the two sends.
#[tokio::test(flavor = "current_thread")]
async fn subscribe_during_teardown_is_already_terminated() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    let temp = tempfile::tempdir().expect("temp dir");
    std::env::set_var("THEATER_HOME", temp.path());

    let theater_tx = start_runtime();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let subject_wasm =
        std::fs::read(wasm_path("state-test", "state_test_actor.wasm")).expect("read subject wasm");
    let subject = spawn_with_parent(&theater_tx, subject_wasm, "t-subject", None).await;

    // Queue the stop and the subscribe with no await between them. The runtime
    // handles them in order, and the actor stays registered (as `Stopping`)
    // until its teardown completes, which is reported by a later command.
    let (stop_tx, _stop_rx) = oneshot::channel();
    theater_tx
        .send(TheaterCommand::StopActor {
            actor_id: subject,
            response_tx: stop_tx,
        })
        .expect("send StopActor");
    let (event_tx, _event_rx) = mpsc::channel(16);
    let reply = subscribe(&theater_tx, subject, event_tx);
    assert_eq!(
        reply.await.expect("reply"),
        SubscribeReply::AlreadyTerminated(theater::events::lifecycle::TerminationCause::Stopped)
    );
}

/// `monitor` of an unknown id returns `err` to the actor (ticket 0053 T1).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monitor_of_unknown_actor_is_an_error() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    let temp = tempfile::tempdir().expect("temp dir");
    std::env::set_var("THEATER_HOME", temp.path());

    let theater_tx = start_runtime();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let monitor_wasm = std::fs::read(wasm_path("monitor-test", "monitor_test_actor.wasm"))
        .expect("read monitor wasm");
    let monitor = spawn_with_init(
        &theater_tx,
        monitor_wasm,
        "u-monitor",
        id_init_state(theater::id::TheaterId::generate()),
    )
    .await;
    assert_eq!(
        monitor_received(&theater_tx, monitor).await.as_deref(),
        Some("monitor-err: no such actor")
    );
}

/// `link` of an unknown id is refused, and the caller keeps running: there is
/// no subscription to fire, and nothing stops it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn link_of_unknown_actor_keeps_the_caller_running() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    let temp = tempfile::tempdir().expect("temp dir");
    std::env::set_var("THEATER_HOME", temp.path());

    let theater_tx = start_runtime();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let linker_wasm =
        std::fs::read(wasm_path("link-test", "link_test_actor.wasm")).expect("read link wasm");
    let linker = spawn_with_init(
        &theater_tx,
        linker_wasm,
        "u-linker",
        id_init_state(theater::id::TheaterId::generate()),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(is_alive(&theater_tx, linker).await, "linker still running");
}

/// A subject that completes normally does not take its linked actor with it
/// (ticket 0053 T4). Completion is the subject's own `shutdown`, which the
/// `self` handler reports as `ShuttingDown`; the test sends it directly.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn link_does_not_fire_on_completed() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    let temp = tempfile::tempdir().expect("temp dir");
    std::env::set_var("THEATER_HOME", temp.path());

    let theater_tx = start_runtime();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let subject_wasm =
        std::fs::read(wasm_path("state-test", "state_test_actor.wasm")).expect("read subject wasm");
    let subject = spawn_with_parent(&theater_tx, subject_wasm, "c-subject", None).await;
    let linker_wasm =
        std::fs::read(wasm_path("link-test", "link_test_actor.wasm")).expect("read link wasm");
    let linker =
        spawn_with_init(&theater_tx, linker_wasm, "c-linker", id_init_state(subject)).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    theater_tx
        .send(TheaterCommand::ShuttingDown {
            actor_id: subject,
            data: None,
        })
        .expect("send ShuttingDown");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while is_alive(&theater_tx, subject).await {
        assert!(
            std::time::Instant::now() < deadline,
            "subject did not complete"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        is_alive(&theater_tx, linker).await,
        "linker was stopped by its subject's normal completion"
    );
}

/// A subject that traps (`Panicked`) does take its linked actor with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn link_fires_on_panicked() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    let temp = tempfile::tempdir().expect("temp dir");
    std::env::set_var("THEATER_HOME", temp.path());

    let theater_tx = start_runtime();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let subject_wasm = std::fs::read(wasm_path("panic-child", "panic_child_actor.wasm"))
        .expect("read panic-child wasm");
    let subject = spawn_with_parent(&theater_tx, subject_wasm, "f-subject", None).await;
    let linker_wasm =
        std::fs::read(wasm_path("link-test", "link_test_actor.wasm")).expect("read link wasm");
    let linker =
        spawn_with_init(&theater_tx, linker_wasm, "f-linker", id_init_state(subject)).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        is_alive(&theater_tx, linker).await,
        "linker alive after linking"
    );

    let handle = actor_handle(&theater_tx, subject).await;
    assert!(
        handle
            .call_function(
                "theater:simple/panic-child.boom".to_string(),
                Value::Tuple(vec![]),
            )
            .await
            .is_err(),
        "boom should trap"
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while is_alive(&theater_tx, linker).await {
        assert!(
            std::time::Instant::now() < deadline,
            "linker was not peer-killed when its linked subject trapped"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// An actor can't link to or monitor itself (ticket 0053 T2): that can only
/// loop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn self_monitor_is_an_error() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    let temp = tempfile::tempdir().expect("temp dir");
    std::env::set_var("THEATER_HOME", temp.path());

    let theater_tx = start_runtime();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let monitor_wasm = std::fs::read(wasm_path("monitor-test", "monitor_test_actor.wasm"))
        .expect("read monitor wasm");
    let no_subject = Value::Option {
        inner_type: ValueType::List(Box::new(ValueType::U8)),
        value: None,
    };
    let me = spawn_with_init(&theater_tx, monitor_wasm, "self-monitor", no_subject).await;
    actor_handle(&theater_tx, me)
        .await
        .call_function(
            "theater:simple/monitor-test.watch".to_string(),
            Value::Tuple(vec![Value::String(format!("all:{me}"))]),
        )
        .await
        .expect("watch call");
    assert_eq!(
        monitor_received(&theater_tx, me).await.as_deref(),
        Some("monitor-err: cannot link/monitor self")
    );
}

/// Two actors watching each other's whole chain (`monitor-filtered(any)`)
/// stay responsive (ticket 0053 T2). Each delivery adds events that are
/// delivered back, so the stream grows without bound; the lifecycle handler
/// drains its channel without waiting on the actor's wasm, so the subjects
/// are never held up, and it drops what its queue can't hold and reports the
/// count as a `monitor-dropped:<n>` delivery.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mutual_whole_chain_monitors_stay_responsive_and_report_drops() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    let temp = tempfile::tempdir().expect("temp dir");
    std::env::set_var("THEATER_HOME", temp.path());

    let theater_tx = start_runtime();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let monitor_wasm = std::fs::read(wasm_path("monitor-test", "monitor_test_actor.wasm"))
        .expect("read monitor wasm");
    let no_subject = Value::Option {
        inner_type: ValueType::List(Box::new(ValueType::U8)),
        value: None,
    };
    let a = spawn_with_init(&theater_tx, monitor_wasm.clone(), "y-a", no_subject.clone()).await;
    let b = spawn_with_init(&theater_tx, monitor_wasm, "y-b", no_subject).await;
    let ha = actor_handle(&theater_tx, a).await;
    let hb = actor_handle(&theater_tx, b).await;
    let watch = "theater:simple/monitor-test.watch".to_string();
    ha.call_function(
        watch.clone(),
        Value::Tuple(vec![Value::String(format!("all:{b}"))]),
    )
    .await
    .expect("a watches b");
    hb.call_function(watch, Value::Tuple(vec![Value::String(format!("all:{a}"))]))
        .await
        .expect("b watches a");

    for _ in 0..1000 {
        tokio::time::timeout(
            Duration::from_secs(10),
            ha.call_function(
                "theater:simple/actor.get-state".to_string(),
                Value::Tuple(vec![]),
            ),
        )
        .await
        .expect("a stopped answering")
        .expect("call into a failed");
    }

    let field = |id, name: &'static str| {
        let tx = theater_tx.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(10), monitor_field(&tx, id, name))
                .await
                .expect("stopped answering")
        }
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let dropped = |v: Option<Value>| match v {
            Some(Value::U32(n)) => n,
            _ => 0,
        };
        let (da, db) = (
            dropped(field(a, "dropped").await),
            dropped(field(b, "dropped").await),
        );
        if da + db > 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no monitor-dropped delivery was reported"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
