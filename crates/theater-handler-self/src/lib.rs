//! # Runtime Handler
//!
//! Provides runtime information and control capabilities to WebAssembly actors in the Theater system.
//! This handler allows actors to log messages, get state information, and request shutdown.

use std::future::Future;
use std::pin::Pin;
use tracing::info;

use serde::{Deserialize, Serialize};
use theater::actor::handle::ActorHandle;
use theater::config::permissions::RuntimePermissions;
use theater::handler::{Handler, HandlerContext, SharedActorInstance};
use theater::messages::TheaterCommand;
use theater::shutdown::ShutdownReceiver;
use tokio::sync::mpsc::UnboundedSender;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SelfHostConfig {}

// Pack integration
use theater::pack_bridge::{
    pact_result_host_fn, parse_pact, plain_host_fn, InterfaceImpl, TypeHash, Value,
};

// ============================================================================
// Interface Declarations
// ============================================================================

/// Embedded runtime.pact file content
const RUNTIME_PACT: &str = include_str!("../self.pact");

/// Declare the theater:simple/self interface from the pact file.
///
/// Functions:
/// - log(msg: string) -> ()
/// - self() -> string (this actor's own id)
/// - shutdown(data: option<list<u8>>) -> result<(), string>
fn runtime_interface() -> InterfaceImpl {
    let pact = parse_pact(RUNTIME_PACT).expect("embedded runtime.pact should be valid");
    InterfaceImpl::from_pact(&pact)
}

/// Handler for providing runtime information and control to WebAssembly actors
#[derive(Clone)]
pub struct SelfHandler {
    #[allow(dead_code)]
    config: SelfHostConfig,
    theater_tx: UnboundedSender<TheaterCommand>,
    #[allow(dead_code)]
    permissions: Option<RuntimePermissions>,
    /// Whether to print actor logs to stdout
    show_logs: bool,
}

impl SelfHandler {
    pub fn new(
        config: SelfHostConfig,
        theater_tx: UnboundedSender<TheaterCommand>,
        permissions: Option<RuntimePermissions>,
    ) -> Self {
        Self {
            config,
            theater_tx,
            permissions,
            show_logs: true, // Default to showing logs
        }
    }

    /// Set whether to print actor logs to stdout
    pub fn with_show_logs(mut self, show_logs: bool) -> Self {
        self.show_logs = show_logs;
        self
    }

    /// Get the interface declarations for this handler.
    pub fn interfaces(&self) -> Vec<InterfaceImpl> {
        vec![runtime_interface()]
    }
}

impl Handler for SelfHandler {
    fn create_instance(
        &self,
        _config: Option<&theater::config::actor_manifest::HandlerConfig>,
    ) -> Box<dyn Handler> {
        Box::new(self.clone())
    }

    fn setup(
        &mut self,
        _actor_handle: ActorHandle,
        _actor_instance: SharedActorInstance,
        shutdown_receiver: ShutdownReceiver,
        _event_rx: theater::handler::HandlerEventReceiver,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> {
        info!("Runtime handler setup");

        Box::pin(async {
            // Runtime handler doesn't need a background task, but we should wait for shutdown
            shutdown_receiver.wait_for_shutdown().await;
            info!("Runtime handler received shutdown signal");
            Ok(())
        })
    }

    fn register_host_functions(
        &mut self,
        imports: &mut theater::pack_bridge::HostImports,
        ctx: &mut HandlerContext,
    ) -> anyhow::Result<()> {
        info!("Setting up runtime host functions (Pack)");

        // Check if the interface is already satisfied by another handler
        if ctx.is_satisfied("theater:simple/self") {
            info!("theater:simple/self already satisfied by another handler, skipping");
            return Ok(());
        }

        let theater_tx = self.theater_tx.clone();
        let show_logs = self.show_logs;
        let id = ctx
            .actor_id
            .ok_or_else(|| anyhow::anyhow!("actor_id not set in HandlerContext"))?;

        // Log function: log(msg: string)
        // Actor logs are printed directly to stdout (configurable via show_logs).
        imports.define(
            "theater:simple/self",
            "log",
            plain_host_fn(move |input: Value| async move {
                if show_logs {
                    if let Value::String(msg) = &input {
                        // Print to stdout with short actor ID prefix
                        let short_id = &id.to_string()[..8.min(id.to_string().len())];
                        println!("[{}] {}", short_id, msg);
                    }
                }
                Value::Tuple(vec![])
            }),
        );

        // Self function: self() -> string
        // Returns this actor's own id as a string.
        imports.define(
            "theater:simple/self",
            "self",
            plain_host_fn(move |_input: Value| async move { Value::String(id.to_string()) }),
        );

        // Shutdown function: shutdown(data: option<list<u8>>) -> result<(), string>
        imports.define(
            "theater:simple/self",
            "shutdown",
            pact_result_host_fn(move |input: Value| {
                let theater_tx = theater_tx.clone();

                async move {
                    // Parse input: option<list<u8>>
                    let data: Option<Vec<u8>> = match input {
                        Value::Option {
                            value: Some(inner), ..
                        } => match *inner {
                            Value::Bytes(b) => Some(b),
                            Value::List { items, .. } => {
                                let result: Result<Vec<u8>, _> = items
                                    .into_iter()
                                    .map(|v| match v {
                                        Value::U8(b) => Ok(b),
                                        _ => Err("expected u8"),
                                    })
                                    .collect();
                                result.ok()
                            }
                            _ => None,
                        },
                        Value::Option { value: None, .. } => None,
                        _ => None,
                    };

                    let actor_id = id;

                    info!("[ACTOR] [{}] Shutdown requested: {:?}", actor_id, data);

                    // Spawn the shutdown command send as a fire-and-forget task.
                    // This prevents a deadlock where:
                    // 1. shutdown() awaits send(), yielding to tokio
                    // 2. Theater receives ShuttingDown, calls stop_actor
                    // 3. stop_actor sends Shutdown to handler's control loop
                    // 4. Control loop tries to join operation_handle
                    // 5. But operation_handle is blocked waiting for shutdown() to return
                    //
                    // By spawning, shutdown() returns immediately, allowing the
                    // operation to complete before the theater processes ShuttingDown.
                    tokio::spawn(async move {
                        if let Err(e) =
                            theater_tx.send(TheaterCommand::ShuttingDown { actor_id, data })
                        {
                            tracing::error!(
                                "[ACTOR] [{}] Failed to send ShuttingDown: {}",
                                actor_id,
                                e
                            );
                        }
                    });

                    Ok::<Value, Value>(Value::Tuple(vec![]))
                }
            }),
        );

        // panic(reason: string) -> result<_, string>: this actor panics, and stops
        // with reason recorded in its terminal event (0279). An export's err is an
        // answer to its caller and leaves the actor running; a panic, like a trap,
        // stops it. The command is sent from a spawned task, as shutdown's is, so
        // panic() returns before the runtime stops the actor.
        let theater_tx_panic = self.theater_tx.clone();
        imports.define(
            "theater:simple/self",
            "panic",
            pact_result_host_fn(move |input: Value| {
                let theater_tx = theater_tx_panic.clone();
                async move {
                    let reason = match input {
                        Value::String(s) => s,
                        other => format!("{:?}", other),
                    };
                    let actor_id = id;
                    info!("[ACTOR] [{}] panic: {}", actor_id, reason);
                    tokio::spawn(async move {
                        let error = theater::actor::types::ActorError::Panicked(reason);
                        if let Err(e) =
                            theater_tx.send(TheaterCommand::ActorError { actor_id, error })
                        {
                            tracing::error!("[ACTOR] [{}] Failed to send panic: {}", actor_id, e);
                        }
                    });
                    Ok::<Value, Value>(Value::Tuple(vec![]))
                }
            }),
        );

        ctx.mark_satisfied("theater:simple/self");
        Ok(())
    }

    fn supports_composite(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "self"
    }

    fn imports(&self) -> Option<Vec<String>> {
        let mut imports: Vec<String> = self
            .interfaces()
            .iter()
            .map(|i| i.name().to_string())
            .collect();
        // Add additional interface dependencies
        imports.push("theater:simple/types".to_string());
        Some(imports)
    }

    fn exports(&self) -> Option<Vec<String>> {
        Some(vec!["theater:simple/actor".to_string()])
    }

    fn interface_hashes(&self) -> Vec<(String, TypeHash)> {
        self.interfaces()
            .iter()
            .map(|i| (i.name().to_string(), i.hash()))
            .collect()
    }

    fn interfaces(&self) -> Vec<theater::pack_bridge::InterfaceImpl> {
        vec![runtime_interface()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use theater::pack_bridge::{compute_interface_hashes, Arena, Function, Param, Type};
    use tokio::sync::mpsc;

    #[test]
    fn test_runtime_handler_creation() {
        let config = SelfHostConfig {};
        let (tx, _rx) = mpsc::unbounded_channel();

        let handler = SelfHandler::new(config, tx, None);
        assert_eq!(handler.name(), "self");

        let imports = handler.imports().unwrap();
        assert!(imports.contains(&"theater:simple/self".to_string()));
        assert!(imports.contains(&"theater:simple/types".to_string()));

        assert_eq!(
            handler.exports(),
            Some(vec!["theater:simple/actor".to_string()])
        );
    }

    #[test]
    fn test_runtime_interface_hash_determinism() {
        // Creating the interface twice should produce the same hash
        let interface1 = runtime_interface();
        let interface2 = runtime_interface();
        assert_eq!(interface1.hash(), interface2.hash());
    }

    #[test]
    fn test_runtime_handler_interface_hashes() {
        let config = SelfHostConfig {};
        let (tx, _rx) = mpsc::unbounded_channel();
        let handler = SelfHandler::new(config, tx, None);

        let hashes = handler.interface_hashes();
        assert_eq!(hashes.len(), 1);
        assert_eq!(hashes[0].0, "theater:simple/self");

        // Hash should be non-zero
        assert!(!hashes[0].1.as_bytes().iter().all(|&b| b == 0));
    }

    #[test]
    fn test_hash_matching_between_actor_and_handler() {
        // Build an Arena representing an actor that imports theater:simple/self
        // with the same function signatures as SelfHandler provides
        let mut package = Arena::new("package");

        // Build imports section
        let mut imports_section = Arena::new("imports");
        let mut runtime_interface = Arena::new("theater:simple/self");

        // Add functions matching the runtime interface definition
        runtime_interface.add_function(Function::with_signature(
            "log",
            vec![Param::new("msg", Type::String)],
            vec![], // returns ()
        ));
        runtime_interface.add_function(Function::with_signature(
            "self",
            vec![],
            vec![Type::String], // returns actor id as string
        ));
        runtime_interface.add_function(Function::with_signature(
            "shutdown",
            vec![Param::new(
                "data",
                Type::Option(Box::new(Type::List(Box::new(Type::U8)))),
            )],
            // Note: result<_, string> uses Bool for ok type to match pack-guest-macros convention
            vec![Type::Result {
                ok: Box::new(Type::Bool),
                err: Box::new(Type::String),
            }],
        ));
        runtime_interface.add_function(Function::with_signature(
            "panic",
            vec![Param::new("reason", Type::String)],
            vec![Type::Result {
                ok: Box::new(Type::Bool),
                err: Box::new(Type::String),
            }],
        ));

        imports_section.add_child(runtime_interface);
        package.add_child(imports_section);

        // Add empty exports section
        let exports_section = Arena::new("exports");
        package.add_child(exports_section);

        // Compute the actor-side import interface hashes directly from the arena
        // (same primitives the runtime read side uses).
        let import_hashes = compute_interface_hashes(&package, "imports");

        // The import hashes should include theater:simple/self
        assert!(!import_hashes.is_empty(), "should have import hashes");

        let actor_runtime_hash = import_hashes
            .iter()
            .find(|h| h.name == "theater:simple/self")
            .expect("should have theater:simple/self import hash");

        // Get the handler's interface hash
        let config = SelfHostConfig {};
        let (tx, _rx) = mpsc::unbounded_channel();
        let handler = SelfHandler::new(config, tx, None);
        let handler_hashes = handler.interface_hashes();

        let handler_runtime_hash = handler_hashes
            .iter()
            .find(|(name, _)| name == "theater:simple/self")
            .expect("handler should provide theater:simple/self");

        // The hashes should match!
        assert_eq!(
            actor_runtime_hash.hash, handler_runtime_hash.1,
            "Actor's import hash should match handler's interface hash"
        );
    }

    #[test]
    fn test_hash_mismatch_detection() {
        // Build an Arena with a DIFFERENT function signature
        // This should produce a different hash, demonstrating mismatch detection
        let mut package = Arena::new("package");

        let mut imports_section = Arena::new("imports");
        let mut runtime_interface = Arena::new("theater:simple/self");

        // Add a function with WRONG signature (wrong param type)
        runtime_interface.add_function(Function::with_signature(
            "log",
            vec![Param::new("msg", Type::S32)], // WRONG: should be String
            vec![],
        ));

        imports_section.add_child(runtime_interface);
        package.add_child(imports_section);
        package.add_child(Arena::new("exports"));

        let import_hashes = compute_interface_hashes(&package, "imports");

        let actor_hash = import_hashes
            .iter()
            .find(|h| h.name == "theater:simple/self")
            .expect("should have import hash");

        // Get handler hash
        let config = SelfHostConfig {};
        let (tx, _rx) = mpsc::unbounded_channel();
        let handler = SelfHandler::new(config, tx, None);
        let handler_hash = &handler.interface_hashes()[0].1;

        // Hashes should NOT match due to different function signature
        assert_ne!(
            actor_hash.hash, *handler_hash,
            "Mismatched signatures should produce different hashes"
        );
    }
}
