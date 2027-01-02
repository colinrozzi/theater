//! Integration test for actor shutdown timing.
//!
//! This test verifies that actors shut down quickly (within 2 seconds),
//! not hitting the 10-second timeout that indicates a bug in shutdown handling.
//!
//! The test:
//! 1. Creates a TheaterRuntime
//! 2. Spawns a minimal actor
//! 3. Stops the actor
//! 4. Asserts shutdown completes within 2 seconds

use std::sync::Arc;
use std::time::{Duration, Instant};
use theater::config::actor_manifest::{HandlerConfig, ManifestConfig};
use theater::config::inheritance::HandlerPermissionPolicy;
use theater::events::lifecycle::{ActorLifecycleEvent, TerminationCause};
use theater::events::{decode_chain_event_payload, ChainEventPayload};
use theater::handler::HandlerRegistry;
use theater::messages::default_init_state;
use theater::messages::TheaterCommand;
use theater::utils::ResourceCache;
use theater_handler_loop::LoopHandler;
use theater_handler_message_server::{MessageRouter, MessageServerHandler};
use theater_handler_rpc::RpcHandler;
use theater_handler_runtime::{RuntimeHandler, RuntimeHostConfig};
use theater_handler_self::{SelfHandler, SelfHostConfig};
use theater_handler_store::{StoreHandler, StoreHandlerConfig};
use theater_handler_tcp::{TcpHandler, TcpHandlerConfig};
use theater_handler_timer::{TimerHandler, TimerHandlerConfig};
use tokio::sync::{mpsc, oneshot};
use tracing::info;

/// Return an actor member's wasm as-is. As of packr 0.11.0 an actor is a plain
/// cargo build (`setup_guest!()` links the allocator in), so a plain-built
/// member is directly loadable — no composition step. Identity shim kept so the
/// tests below read unchanged; the shutdown-test actor must be built plain
/// (packr-guest 0.11.0, no fixed-base recipe).
fn link_self_contained(member: Vec<u8>) -> Vec<u8> {
    member
}

/// Maximum acceptable shutdown time - if it takes longer, we have a bug
const MAX_SHUTDOWN_TIME: Duration = Duration::from_secs(2);

/// Timeout for the entire test
const TEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Helper to create a minimal manifest config for testing
fn create_test_manifest(name: &str, wasm_path: &str) -> ManifestConfig {
    ManifestConfig {
        name: name.to_string(),
        version: "0.1.0".to_string(),
        package: wasm_path.to_string(),
        description: None,
        long_description: None,
        initial_state: None,
        static_package: false,
        permission_policy: HandlerPermissionPolicy::default(),
        handlers: vec![HandlerConfig::unit("self")],
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_actor_shutdown_timing() {
    // Initialize tracing for test output
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info,theater=debug")
        .try_init();

    // Set up THEATER_HOME for any handlers that need it
    let temp_dir = tempfile::tempdir().expect("Failed to create temp directory");
    std::env::set_var("THEATER_HOME", temp_dir.path());

    // Load the shutdown-test actor WASM
    let wasm_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../test-actors/shutdown-test/target/wasm32-unknown-unknown/release/shutdown_test_actor.wasm"
    );

    let member = match std::fs::read(wasm_path) {
        Ok(bytes) => bytes,
        Err(e) => {
            panic!(
                "Failed to read shutdown-test WASM from {}: {}. \n\
                 Build it first with: \n\
                 cd test-actors/shutdown-test && cargo build --release",
                wasm_path, e
            );
        }
    };
    let wasm_bytes = link_self_contained(member);

    info!("Loaded shutdown-test WASM: {} bytes", wasm_bytes.len());

    // Create theater runtime channels
    let (theater_tx, theater_rx) = mpsc::unbounded_channel::<TheaterCommand>();
    let theater_tx_clone = theater_tx.clone();

    // Create handler registry with runtime handler
    let mut handler_registry = HandlerRegistry::new();
    let runtime_config = SelfHostConfig {};
    handler_registry.register(SelfHandler::new(runtime_config, theater_tx.clone(), None));

    // Create and start the theater runtime
    let runtime_handle = tokio::spawn(async move {
        let mut runtime = theater::theater_runtime::TheaterRuntime::new(
            theater_tx_clone,
            theater_rx,
            handler_registry,
            Arc::new(ResourceCache::new()),
            theater_native::TokioSpawn,
        )
        .await
        .expect("Failed to create runtime");

        runtime.run().await
    });

    // Give runtime a moment to start
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Create manifest for the test actor
    let manifest = create_test_manifest("shutdown-test", wasm_path);

    // Spawn the actor
    info!("=== Spawning actor ===");
    let (spawn_tx, spawn_rx) = oneshot::channel();
    theater_tx
        .send(TheaterCommand::SpawnActor {
            actor_id: None,
            wait: true,
            wasm_bytes: wasm_bytes.clone(),
            name: Some("shutdown-test".to_string()),
            manifest: Some(manifest),
            init_state: default_init_state(),
            response_tx: spawn_tx,
            subscription_tx: None,
            parent_id: None,
        })
        .expect("Failed to send spawn command");

    let actor_id = tokio::time::timeout(Duration::from_secs(5), spawn_rx)
        .await
        .expect("Timeout waiting for spawn response")
        .expect("Spawn channel closed")
        .expect("Failed to spawn actor");

    info!("Actor spawned: {:?}", actor_id);

    // Give the actor a moment to fully initialize
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Now stop the actor and measure how long it takes
    info!("=== Stopping actor ===");
    let (stop_tx, stop_rx) = oneshot::channel();
    let stop_start = Instant::now();

    theater_tx
        .send(TheaterCommand::StopActor {
            actor_id,
            response_tx: stop_tx,
        })
        .expect("Failed to send stop command");

    // Wait for stop to complete
    let stop_result = tokio::time::timeout(TEST_TIMEOUT, stop_rx)
        .await
        .expect("Test timeout - actor shutdown took too long")
        .expect("Stop channel closed");

    let shutdown_duration = stop_start.elapsed();

    info!(
        "Actor shutdown completed in {:?} (result: {:?})",
        shutdown_duration, stop_result
    );

    // Assert shutdown was fast
    assert!(
        shutdown_duration < MAX_SHUTDOWN_TIME,
        "Actor shutdown took {:?}, which exceeds the maximum acceptable time of {:?}. \
         This indicates a bug in shutdown handling - likely a handler not responding to shutdown signals.",
        shutdown_duration,
        MAX_SHUTDOWN_TIME
    );

    info!("=== Shutdown timing test PASSED ===");
    info!(
        "Shutdown completed in {:?} (limit: {:?})",
        shutdown_duration, MAX_SHUTDOWN_TIME
    );

    // Clean up - tell runtime to stop
    drop(theater_tx);

    // Wait for runtime to exit
    let _ = tokio::time::timeout(Duration::from_secs(2), runtime_handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_multiple_actor_shutdown_timing() {
    // Initialize tracing for test output
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info,theater=debug")
        .try_init();

    // Set up THEATER_HOME
    let temp_dir = tempfile::tempdir().expect("Failed to create temp directory");
    std::env::set_var("THEATER_HOME", temp_dir.path());

    // Load the shutdown-test actor WASM
    let wasm_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../test-actors/shutdown-test/target/wasm32-unknown-unknown/release/shutdown_test_actor.wasm"
    );

    let member = match std::fs::read(wasm_path) {
        Ok(bytes) => bytes,
        Err(e) => {
            panic!(
                "Failed to read shutdown-test WASM from {}: {}",
                wasm_path, e
            );
        }
    };
    let wasm_bytes = link_self_contained(member);

    // Create theater runtime
    let (theater_tx, theater_rx) = mpsc::unbounded_channel::<TheaterCommand>();
    let theater_tx_clone = theater_tx.clone();
    let mut handler_registry = HandlerRegistry::new();
    let runtime_config = SelfHostConfig {};
    handler_registry.register(SelfHandler::new(runtime_config, theater_tx.clone(), None));

    let runtime_handle = tokio::spawn(async move {
        let mut runtime = theater::theater_runtime::TheaterRuntime::new(
            theater_tx_clone,
            theater_rx,
            handler_registry,
            Arc::new(ResourceCache::new()),
            theater_native::TokioSpawn,
        )
        .await
        .expect("Failed to create runtime");

        runtime.run().await
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    // Spawn multiple actors
    let num_actors = 3;
    let mut actor_ids = Vec::new();

    for i in 0..num_actors {
        let manifest = create_test_manifest(&format!("shutdown-test-{}", i), wasm_path);

        let (spawn_tx, spawn_rx) = oneshot::channel();
        theater_tx
            .send(TheaterCommand::SpawnActor {
                actor_id: None,
                wait: true,
                wasm_bytes: wasm_bytes.clone(),
                name: Some(format!("shutdown-test-{}", i)),
                manifest: Some(manifest),
                init_state: default_init_state(),
                response_tx: spawn_tx,
                subscription_tx: None,
                parent_id: None,
            })
            .expect("Failed to send spawn command");

        let actor_id = tokio::time::timeout(Duration::from_secs(5), spawn_rx)
            .await
            .expect("Timeout waiting for spawn")
            .expect("Channel closed")
            .expect("Failed to spawn");

        info!("Spawned actor {}: {:?}", i, actor_id);
        actor_ids.push(actor_id);
    }

    tokio::time::sleep(Duration::from_millis(100)).await;

    // Stop all actors and measure total time
    info!("=== Stopping {} actors ===", num_actors);
    let total_start = Instant::now();

    for (i, actor_id) in actor_ids.iter().enumerate() {
        let (stop_tx, stop_rx) = oneshot::channel();
        let stop_start = Instant::now();

        theater_tx
            .send(TheaterCommand::StopActor {
                actor_id: *actor_id,
                response_tx: stop_tx,
            })
            .expect("Failed to send stop command");

        let _ = tokio::time::timeout(TEST_TIMEOUT, stop_rx)
            .await
            .expect("Timeout stopping actor")
            .expect("Channel closed");

        let duration = stop_start.elapsed();
        info!("Actor {} shutdown in {:?}", i, duration);

        assert!(
            duration < MAX_SHUTDOWN_TIME,
            "Actor {} shutdown took {:?}, exceeds {:?}",
            i,
            duration,
            MAX_SHUTDOWN_TIME
        );
    }

    let total_duration = total_start.elapsed();
    info!(
        "=== All {} actors stopped in {:?} ===",
        num_actors, total_duration
    );

    // Total time should be reasonable (not num_actors * 10 seconds)
    let max_total = MAX_SHUTDOWN_TIME * (num_actors as u32) + Duration::from_secs(1);
    assert!(
        total_duration < max_total,
        "Total shutdown time {:?} exceeds expected {:?}",
        total_duration,
        max_total
    );

    drop(theater_tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), runtime_handle).await;
}

/// The full-runtime graceful drain: a single `ShutdownRuntime` must gracefully
/// tear down EVERY live actor — not just break the loop — then exit on its own.
///
/// Before the drain fix, `ShutdownRuntime` was a bare `break`: actors were
/// dropped without graceful teardown (no `wait_for_shutdown`, no TCP
/// `close_notify`, no terminal event). Here we spawn several actors, send ONE
/// `ShutdownRuntime`, and assert every actor emits `Terminated { Stopped }`
/// (the graceful cause, not `Killed`) and the runtime exits promptly — well
/// under the 10s drain deadline, i.e. it drained rather than deadline-killed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_shutdown_runtime_drains_all_actors() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info,theater=debug")
        .try_init();

    let temp_dir = tempfile::tempdir().expect("Failed to create temp directory");
    std::env::set_var("THEATER_HOME", temp_dir.path());

    let wasm_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../test-actors/shutdown-test/target/wasm32-unknown-unknown/release/shutdown_test_actor.wasm"
    );
    let member = std::fs::read(wasm_path).unwrap_or_else(|e| {
        panic!(
            "Failed to read shutdown-test WASM from {}: {}",
            wasm_path, e
        )
    });
    let wasm_bytes = link_self_contained(member);

    let (theater_tx, theater_rx) = mpsc::unbounded_channel::<TheaterCommand>();
    let theater_tx_clone = theater_tx.clone();
    let mut handler_registry = HandlerRegistry::new();
    handler_registry.register(SelfHandler::new(
        SelfHostConfig {},
        theater_tx.clone(),
        None,
    ));

    // Global subscription: observe terminal events to prove graceful teardown.
    let (events_tx, mut events_rx) = mpsc::channel(256);

    let runtime_handle = tokio::spawn(async move {
        let mut runtime = theater::theater_runtime::TheaterRuntime::new(
            theater_tx_clone,
            theater_rx,
            handler_registry,
            Arc::new(ResourceCache::new()),
            theater_native::TokioSpawn,
        )
        .await
        .expect("Failed to create runtime");
        runtime.add_global_subscription(events_tx);
        runtime.run().await
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    // Spawn several actors.
    let num_actors = 3usize;
    let mut actor_ids = std::collections::HashSet::new();
    for i in 0..num_actors {
        let manifest = create_test_manifest(&format!("shutdown-test-{}", i), wasm_path);
        let (spawn_tx, spawn_rx) = oneshot::channel();
        theater_tx
            .send(TheaterCommand::SpawnActor {
                actor_id: None,
                wait: true,
                wasm_bytes: wasm_bytes.clone(),
                name: Some(format!("shutdown-test-{}", i)),
                manifest: Some(manifest),
                init_state: default_init_state(),
                response_tx: spawn_tx,
                subscription_tx: None,
                parent_id: None,
            })
            .expect("Failed to send spawn command");
        let id = tokio::time::timeout(Duration::from_secs(5), spawn_rx)
            .await
            .expect("Timeout waiting for spawn")
            .expect("Spawn channel closed")
            .expect("Failed to spawn");
        actor_ids.insert(id);
    }
    assert_eq!(actor_ids.len(), num_actors, "expected distinct actor ids");
    tokio::time::sleep(Duration::from_millis(100)).await;

    // ONE runtime-wide shutdown — NOT per-actor StopActor.
    let drain_start = Instant::now();
    theater_tx
        .send(TheaterCommand::ShutdownRuntime)
        .expect("Failed to send ShutdownRuntime");

    // Every actor must emit a graceful terminal event (Stopped, not Killed).
    let mut stopped = std::collections::HashSet::new();
    let collected = tokio::time::timeout(Duration::from_secs(8), async {
        while stopped.len() < num_actors {
            match events_rx.recv().await {
                Some((actor_id, chain_event)) => {
                    if chain_event.event_type == "terminated" {
                        if let Some(ChainEventPayload::Lifecycle(
                            ActorLifecycleEvent::Terminated { cause },
                        )) = decode_chain_event_payload(&chain_event.data)
                        {
                            assert!(
                                matches!(cause, TerminationCause::Stopped),
                                "actor {:?} drained with non-graceful cause {:?}",
                                actor_id,
                                cause
                            );
                            stopped.insert(actor_id);
                        }
                    }
                }
                None => break, // channel closed (runtime exited)
            }
        }
    })
    .await;
    collected.expect("timed out waiting for all actors to drain gracefully");
    assert_eq!(
        stopped, actor_ids,
        "not every actor emitted a graceful terminal event"
    );

    // The runtime must exit on its own (drain reached empty -> break), promptly.
    let exited = tokio::time::timeout(Duration::from_secs(4), runtime_handle).await;
    assert!(
        exited.is_ok(),
        "runtime did not exit after draining all actors"
    );
    let drain_duration = drain_start.elapsed();
    info!(
        "Full-runtime drain of {} actors completed in {:?}",
        num_actors, drain_duration
    );
    assert!(
        drain_duration < Duration::from_secs(10),
        "drain took {:?} — hit the deadline instead of draining gracefully",
        drain_duration
    );
}

/// Test shutdown timing with the runtime (control) handler registered.
/// The runtime handler runs a background spawn-notification loop that must
/// respond promptly to shutdown signals.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_actor_shutdown_with_runtime_handler() {
    // Initialize tracing for test output
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info,theater=debug")
        .try_init();

    // Set up THEATER_HOME
    let temp_dir = tempfile::tempdir().expect("Failed to create temp directory");
    std::env::set_var("THEATER_HOME", temp_dir.path());

    // Load the shutdown-test actor WASM
    let wasm_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../test-actors/shutdown-test/target/wasm32-unknown-unknown/release/shutdown_test_actor.wasm"
    );

    let member = match std::fs::read(wasm_path) {
        Ok(bytes) => bytes,
        Err(e) => {
            panic!(
                "Failed to read shutdown-test WASM from {}: {}",
                wasm_path, e
            );
        }
    };
    let wasm_bytes = link_self_contained(member);

    info!("Loaded shutdown-test WASM: {} bytes", wasm_bytes.len());

    // Create theater runtime channels
    let (theater_tx, theater_rx) = mpsc::unbounded_channel::<TheaterCommand>();
    let theater_tx_clone = theater_tx.clone();

    // Create handler registry with self AND runtime (control) handlers
    let mut handler_registry = HandlerRegistry::new();
    let self_config = SelfHostConfig {};
    handler_registry.register(SelfHandler::new(self_config, theater_tx.clone(), None));

    // Add runtime (control) handler - its background loop must shut down promptly
    let runtime_config = RuntimeHostConfig {};
    handler_registry.register(RuntimeHandler::new(runtime_config, None));

    // Create and start the theater runtime
    let runtime_handle = tokio::spawn(async move {
        let mut runtime = theater::theater_runtime::TheaterRuntime::new(
            theater_tx_clone,
            theater_rx,
            handler_registry,
            Arc::new(ResourceCache::new()),
            theater_native::TokioSpawn,
        )
        .await
        .expect("Failed to create runtime");

        runtime.run().await
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    // Create manifest with both self and runtime (control) handlers
    let manifest = ManifestConfig {
        name: "shutdown-test-runtime".to_string(),
        version: "0.1.0".to_string(),
        package: wasm_path.to_string(),
        description: None,
        long_description: None,
        initial_state: None,
        static_package: false,
        permission_policy: HandlerPermissionPolicy::default(),
        handlers: vec![HandlerConfig::unit("self"), HandlerConfig::unit("runtime")],
    };

    // Spawn the actor
    info!("=== Spawning actor with runtime handler ===");
    let (spawn_tx, spawn_rx) = oneshot::channel();
    theater_tx
        .send(TheaterCommand::SpawnActor {
            actor_id: None,
            wait: true,
            wasm_bytes: wasm_bytes.clone(),
            name: Some("shutdown-test-runtime".to_string()),
            manifest: Some(manifest),
            init_state: default_init_state(),
            response_tx: spawn_tx,
            subscription_tx: None,
            parent_id: None,
        })
        .expect("Failed to send spawn command");

    let actor_id = tokio::time::timeout(Duration::from_secs(5), spawn_rx)
        .await
        .expect("Timeout waiting for spawn response")
        .expect("Spawn channel closed")
        .expect("Failed to spawn actor");

    info!("Actor spawned: {:?}", actor_id);

    tokio::time::sleep(Duration::from_millis(100)).await;

    // Now stop the actor and measure how long it takes
    info!("=== Stopping actor with runtime handler ===");
    let (stop_tx, stop_rx) = oneshot::channel();
    let stop_start = Instant::now();

    theater_tx
        .send(TheaterCommand::StopActor {
            actor_id,
            response_tx: stop_tx,
        })
        .expect("Failed to send stop command");

    let stop_result = tokio::time::timeout(TEST_TIMEOUT, stop_rx)
        .await
        .expect("Test timeout - actor shutdown took too long")
        .expect("Stop channel closed");

    let shutdown_duration = stop_start.elapsed();

    info!(
        "Actor with runtime handler shutdown completed in {:?} (result: {:?})",
        shutdown_duration, stop_result
    );

    assert!(
        shutdown_duration < MAX_SHUTDOWN_TIME,
        "Actor shutdown with runtime handler took {:?}, exceeds {:?}.",
        shutdown_duration,
        MAX_SHUTDOWN_TIME
    );

    info!("=== Runtime handler shutdown test PASSED ===");

    drop(theater_tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), runtime_handle).await;
}

/// Test shutdown timing with ALL handlers registered.
/// This is a comprehensive test to ensure all handlers properly respond to shutdown.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_actor_shutdown_with_all_handlers() {
    // Initialize tracing for test output
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info,theater=debug")
        .try_init();

    // Set up THEATER_HOME
    let temp_dir = tempfile::tempdir().expect("Failed to create temp directory");
    std::env::set_var("THEATER_HOME", temp_dir.path());

    // Load the shutdown-test actor WASM
    let wasm_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../test-actors/shutdown-test/target/wasm32-unknown-unknown/release/shutdown_test_actor.wasm"
    );

    let member = match std::fs::read(wasm_path) {
        Ok(bytes) => bytes,
        Err(e) => {
            panic!(
                "Failed to read shutdown-test WASM from {}: {}",
                wasm_path, e
            );
        }
    };
    let wasm_bytes = link_self_contained(member);

    info!("Loaded shutdown-test WASM: {} bytes", wasm_bytes.len());

    // Create theater runtime channels
    let (theater_tx, theater_rx) = mpsc::unbounded_channel::<TheaterCommand>();
    let theater_tx_clone = theater_tx.clone();

    // Create handler registry with ALL handlers
    let mut handler_registry = HandlerRegistry::new();

    // Runtime handler
    handler_registry.register(SelfHandler::new(
        SelfHostConfig {},
        theater_tx.clone(),
        None,
    ));

    // Store handler
    handler_registry.register(StoreHandler::new(StoreHandlerConfig::default(), None));

    // Runtime (control) handler
    handler_registry.register(RuntimeHandler::new(RuntimeHostConfig {}, None));

    // Message server handler
    let message_router = MessageRouter::new();
    handler_registry.register(MessageServerHandler::new(None, message_router));

    // RPC handler
    handler_registry.register(RpcHandler::new(theater_tx.clone()));

    // TCP handler
    handler_registry.register(TcpHandler::new(TcpHandlerConfig::default()));

    // Timer handler
    handler_registry.register(TimerHandler::new(TimerHandlerConfig::default()));

    // Loop handler
    handler_registry.register(LoopHandler::new());

    info!("Registered 8 handlers");

    // Create and start the theater runtime
    let runtime_handle = tokio::spawn(async move {
        let mut runtime = theater::theater_runtime::TheaterRuntime::new(
            theater_tx_clone,
            theater_rx,
            handler_registry,
            Arc::new(ResourceCache::new()),
            theater_native::TokioSpawn,
        )
        .await
        .expect("Failed to create runtime");

        runtime.run().await
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    // Create manifest with runtime handler only (the actor only needs runtime)
    // but all handlers are available in the registry
    let manifest = create_test_manifest("shutdown-test-all-handlers", wasm_path);

    // Spawn the actor
    info!("=== Spawning actor with all handlers available ===");
    let (spawn_tx, spawn_rx) = oneshot::channel();
    theater_tx
        .send(TheaterCommand::SpawnActor {
            actor_id: None,
            wait: true,
            wasm_bytes: wasm_bytes.clone(),
            name: Some("shutdown-test-all-handlers".to_string()),
            manifest: Some(manifest),
            init_state: default_init_state(),
            response_tx: spawn_tx,
            subscription_tx: None,
            parent_id: None,
        })
        .expect("Failed to send spawn command");

    let actor_id = tokio::time::timeout(Duration::from_secs(5), spawn_rx)
        .await
        .expect("Timeout waiting for spawn response")
        .expect("Spawn channel closed")
        .expect("Failed to spawn actor");

    info!("Actor spawned: {:?}", actor_id);

    tokio::time::sleep(Duration::from_millis(100)).await;

    // Stop the actor and measure
    info!("=== Stopping actor with all handlers ===");
    let (stop_tx, stop_rx) = oneshot::channel();
    let stop_start = Instant::now();

    theater_tx
        .send(TheaterCommand::StopActor {
            actor_id,
            response_tx: stop_tx,
        })
        .expect("Failed to send stop command");

    let stop_result = tokio::time::timeout(TEST_TIMEOUT, stop_rx)
        .await
        .expect("Test timeout - actor shutdown took too long")
        .expect("Stop channel closed");

    let shutdown_duration = stop_start.elapsed();

    info!(
        "Actor with all handlers shutdown completed in {:?} (result: {:?})",
        shutdown_duration, stop_result
    );

    assert!(
        shutdown_duration < MAX_SHUTDOWN_TIME,
        "Actor shutdown with all handlers took {:?}, exceeds {:?}",
        shutdown_duration,
        MAX_SHUTDOWN_TIME
    );

    info!("=== All handlers shutdown test PASSED ===");

    drop(theater_tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), runtime_handle).await;
}
