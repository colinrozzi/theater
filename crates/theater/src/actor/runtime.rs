//! # Actor Runtime
//!
//! The Actor Runtime is responsible for initializing, running, and managing the lifecycle
//! of WebAssembly actors within the Theater system. It coordinates the various components
//! that an actor needs to function, including execution, handlers, and communication channels.

use crate::actor::handle::ActorHandle;
use crate::actor::store::ActorStore;
use crate::actor::types::ActorError;
use crate::actor::types::ActorOperation;
use crate::events::wasm::WasmEventData;
use crate::events::ChainEventData;
use crate::executor::SpawnedTask;
use crate::handler::HandlerContext;
use crate::handler::HandlerRegistry;
use crate::id::TheaterId;
use crate::interceptor::{RecordingInterceptor, ReplayRecordingInterceptor};
use crate::messages::TheaterCommand;
use crate::pack_bridge::{
    CachingPackRuntime, CallInterceptor, MetadataWithHashes, PackInstance, Value,
};
use packr_core::backend::EngineError;
use packr_core::{CallError, WasmEngine};

use crate::Result;
use crate::ShutdownController;
use crate::ShutdownType;
use crate::StateChain;
use std::sync::Arc;
use tokio::sync::mpsc::{self, Receiver, Sender, UnboundedSender};
use tokio::sync::RwLock;
use tracing::{debug, error, info, warn};

use super::types::ActorControl;
use super::types::ActorInfo;

/// # ActorRuntime
///
/// Coordinates the execution and lifecycle of a single WebAssembly actor within the Theater system.
///
/// `ActorRuntime` provides static methods for building and running actors. It manages the various
/// components that make up an actor's execution environment, including handlers and communication
/// channels. It's responsible for starting the actor, setting up its capabilities via handlers,
/// executing operations, and ensuring proper shutdown.
/// The export the runtime calls to start an actor; its err stops the actor (0279).
const INIT_EXPORT: &str = "theater:simple/actor.init";

pub struct ActorRuntime;

/// # Result of starting an actor
///
/// Represents the outcome of attempting to start an actor.
///
/// This enum provides detailed information about whether an actor was successfully
/// started or encountered errors during initialization. It includes the actor's ID
/// in both success and failure cases, and detailed error information in the failure case.
#[derive(Debug)]
pub enum StartActorResult {
    /// Actor successfully started
    Success(TheaterId),
    /// Actor failed to start with error message
    Failure(TheaterId, String),
    /// Actor failed to start with permission or validation error
    Error(String),
}

#[derive(Debug, thiserror::Error)]
pub enum ActorRuntimeError {
    /// The actor's wasm module failed to instantiate — an unresolved host
    /// import, PIC/packr-version skew, or a trap during instantiation. `detail`
    /// is the full anyhow cause chain.
    #[error("Failed to instantiate actor {id}: {detail}")]
    WasmInstantiationFailed { id: TheaterId, detail: String },

    /// An imported interface's hash did not match any registered handler's —
    /// the actor's function signatures don't match the host implementation.
    /// `detail` carries the actor/handler hashes for diagnosis.
    #[error("{detail}")]
    InterfaceHashMismatch { interface: String, detail: String },

    /// No registered handler provides an interface the actor imports.
    #[error("No handler provides interface '{interface}' required by actor {id}")]
    NoHandlerForInterface { id: TheaterId, interface: String },

    /// The actor exports no `__pack_types` metadata, so its imported interfaces
    /// can't be hash-verified. Fatal — all Pack actors must embed it.
    #[error(
        "Actor {id} has no interface metadata (__pack_types). All actors must embed \
         type metadata for interface verification. Error: {detail}"
    )]
    MissingInterfaceMetadata { id: TheaterId, detail: String },

    /// Caching the actor's function type info (mandatory for host-side type
    /// safety) failed.
    #[error(
        "Failed to cache function types for actor {id}: {detail}. All actors must \
         have valid type metadata."
    )]
    FunctionTypeCacheFailed { id: TheaterId, detail: String },

    #[error("Actor instance not found: {message}")]
    ActorInstanceNotFound { message: String },

    #[error("Actor phase error: expected {expected:?}, found {found:?}. {message}")]
    ActorPhaseError {
        expected: ActorPhase,
        found: ActorPhase,
        message: String,
    },

    #[error("Actor error: {0}")]
    ActorError(#[from] ActorError),

    #[error(transparent)]
    UnknownError(#[from] anyhow::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ActorPhase {
    #[default]
    Starting,
    Running,
    Paused,
    /// The guest trapped, or init answered err. Its state may be half-written,
    /// so the actor never runs again: `Resume` is refused, and only
    /// `ShuttingDown` follows.
    Failed,
    ShuttingDown,
}

impl std::fmt::Display for ActorPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ActorPhase::Starting => write!(f, "Starting"),
            ActorPhase::Running => write!(f, "Running"),
            ActorPhase::Paused => write!(f, "Paused"),
            ActorPhase::Failed => write!(f, "Failed"),
            ActorPhase::ShuttingDown => write!(f, "Shutting Down"),
        }
    }
}

#[derive(Clone)]
pub struct ActorPhaseManager {
    phase_tx: Arc<tokio::sync::watch::Sender<ActorPhase>>,
    phase_rx: tokio::sync::watch::Receiver<ActorPhase>,
    /// Why the actor failed, once it has.
    failure: Arc<std::sync::OnceLock<String>>,
}

impl Default for ActorPhaseManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ActorPhaseManager {
    pub fn new() -> Self {
        let (tx, rx) = tokio::sync::watch::channel(ActorPhase::Starting);
        Self {
            phase_tx: Arc::new(tx),
            phase_rx: rx,
            failure: Arc::default(),
        }
    }

    /// Move to `phase`, unless the actor is past it: nothing follows
    /// `ShuttingDown`, and only `ShuttingDown` follows `Failed`.
    pub fn set_phase(&self, phase: ActorPhase) {
        self.phase_tx.send_if_modified(|current| {
            let stays = match current {
                ActorPhase::ShuttingDown => true,
                ActorPhase::Failed => phase != ActorPhase::ShuttingDown,
                _ => *current == phase,
            };
            if !stays {
                *current = phase;
            }
            !stays
        });
    }

    /// The actor failed: it runs nothing more, and says `why` to whoever calls.
    pub fn fail(&self, why: String) {
        let _ = self.failure.set(why);
        self.set_phase(ActorPhase::Failed);
    }

    /// What a failed actor answers to every call, and to `Resume`.
    pub fn failure(&self) -> Option<ActorError> {
        self.failure.get().cloned().map(ActorError::Panicked)
    }

    pub fn get_phase(&self) -> ActorPhase {
        self.phase_rx.borrow().clone()
    }

    pub fn is_phase(&self, phase: ActorPhase) -> bool {
        *self.phase_rx.borrow() == phase
    }

    pub async fn wait_for_phase(&self, phase: ActorPhase) {
        let mut rx = self.phase_rx.clone();
        let _ = rx.wait_for(|current_phase| *current_phase == phase).await;
    }

    /// Wait while the actor is paused.
    pub async fn wait_while_paused(&self) {
        let mut rx = self.phase_rx.clone();
        let _ = rx.wait_for(|phase| *phase != ActorPhase::Paused).await;
    }

    /// Wait until the actor reaches Running or ShuttingDown.
    /// Returns true if Running, false if ShuttingDown.
    pub async fn wait_for_ready_or_shutdown(&self) -> bool {
        let mut rx = self.phase_rx.clone();
        let _ = rx
            .wait_for(|current_phase| {
                *current_phase == ActorPhase::Running || *current_phase == ActorPhase::ShuttingDown
            })
            .await;
        self.is_phase(ActorPhase::Running)
    }
}

impl ActorRuntime {
    #[allow(clippy::too_many_arguments)]
    pub async fn build_actor_resources<E: crate::executor::Spawn>(
        id: TheaterId,
        name: String,
        wasm_bytes: Vec<u8>,
        pack_runtime: Arc<CachingPackRuntime>,
        chain: Arc<RwLock<StateChain>>,
        handler_registry: HandlerRegistry,
        theater_tx: UnboundedSender<TheaterCommand>,
        operation_tx: Sender<ActorOperation>,
        info_tx: Sender<ActorInfo>,
        control_tx: Sender<ActorControl>,
        actor_phase_manager: ActorPhaseManager,
        actor_instance_wrapper: Arc<RwLock<Option<PackInstance>>>,
        executor: E,
        usage: Arc<crate::actor::usage::UsageCounters>,
    ) -> Result<(ShutdownController, Vec<E::Handle>, MetadataWithHashes), ActorRuntimeError> {
        // ---------------- Checkpoint Setup Initial ----------------

        debug!("Setting up actor store");

        if !actor_phase_manager.is_phase(ActorPhase::Starting) {
            let curr_phase = actor_phase_manager.get_phase();
            return Err(ActorRuntimeError::ActorPhaseError {
                expected: ActorPhase::Starting,
                found: curr_phase,
                message: "phase error found at setup task Checkpoint Setup Initial".into(),
            });
        }

        let handle_operation_tx = operation_tx.clone();
        let actor_handle = ActorHandle::new(handle_operation_tx, info_tx, control_tx);
        let actor_store =
            ActorStore::new(id, theater_tx.clone(), actor_handle.clone(), chain.clone());

        // ----------------- Checkpoint Store Manifest ----------------

        debug!("Storing manifest for actor: {}", id);

        // Checkpoint 1: After manifest storage
        if !actor_phase_manager.is_phase(ActorPhase::Starting) {
            let curr_phase = actor_phase_manager.get_phase();
            return Err(ActorRuntimeError::ActorPhaseError {
                expected: ActorPhase::Starting,
                found: curr_phase,
                message: "phase error found at setup task Checkpoint Store Manifest".into(),
            });
        }

        // ----------------- Checkpoint Load Component -----------------

        if !actor_phase_manager.is_phase(ActorPhase::Starting) {
            let curr_phase = actor_phase_manager.get_phase();
            return Err(ActorRuntimeError::ActorPhaseError {
                expected: ActorPhase::Starting,
                found: curr_phase,
                message: "phase error found at setup task Checkpoint Load Package".into(),
            });
        }

        debug!(
            "Using pre-resolved WASM bytes for actor {} ({} bytes)",
            name,
            wasm_bytes.len()
        );

        // WASM bytes are now passed in directly from spawn_actor()
        // This allows callers to provide pre-compiled WASM or for the
        // theater runtime to resolve the package reference early.

        // ----------------- Checkpoint Get Handlers -----------------

        debug!("Getting handlers from registry");

        if !actor_phase_manager.is_phase(ActorPhase::Starting) {
            let curr_phase = actor_phase_manager.get_phase();
            return Err(ActorRuntimeError::ActorPhaseError {
                expected: ActorPhase::Starting,
                found: curr_phase,
                message: "phase error found at setup task Checkpoint Get Handlers".into(),
            });
        }

        // Get all handlers from the registry
        let mut handlers = handler_registry.get_handlers();
        debug!("Got {} handlers from registry", handlers.len());

        // ----------------- Checkpoint Instantiate with Host Functions -----------------

        debug!("Creating PackInstance with host functions");

        if !actor_phase_manager.is_phase(ActorPhase::Starting) {
            let curr_phase = actor_phase_manager.get_phase();
            return Err(ActorRuntimeError::ActorPhaseError {
                expected: ActorPhase::Starting,
                found: curr_phase,
                message: "phase error found at setup task Checkpoint Instantiate".into(),
            });
        }

        // Create the appropriate interceptor based on mode
        let interceptor: Option<Arc<dyn CallInterceptor>> = if handler_registry.is_replay_mode() {
            // In replay mode, use the expected chain from the registry to look up
            // recorded host function outputs, and record new events to the actor's chain.
            let expected_events = handler_registry
                .replay_chain()
                .expect("Replay mode set but no replay chain provided")
                .clone();
            Some(Arc::new(ReplayRecordingInterceptor::new(
                expected_events,
                chain.clone(),
            )))
        } else {
            Some(Arc::new(RecordingInterceptor::new(chain.clone())))
        };

        // Create shutdown controller early so handlers can subscribe during setup
        let mut shutdown_controller = ShutdownController::new();

        // Create handler context with shutdown controller access. Host functions
        // capture what they need from here (the theater command channel + the
        // actor id) — the capture-based engine threads no store.
        let mut handler_ctx = HandlerContext::with_shutdown_controller(shutdown_controller.clone());
        handler_ctx.actor_id = Some(id);
        handler_ctx.parent_id = handler_registry.parent_id();
        handler_ctx.theater_tx = Some(theater_tx.clone());

        // Build the actor's host-import registry by letting each handler register
        // its host functions. Runs synchronously (no engine involvement yet);
        // per-handler timing here measures registration cost not compile cost.
        let mut imports = packr_core::HostImports::new();
        for handler in handlers.iter_mut() {
            debug!(
                "Registering host functions for handler '{}'",
                handler.name()
            );
            handler
                .register_host_functions(&mut imports, &mut handler_ctx)
                .map_err(|e| {
                    let err = ActorRuntimeError::WasmInstantiationFailed {
                        id,
                        detail: format!(
                            "Handler '{}' host-function registration failed: {:#}",
                            handler.name(),
                            e
                        ),
                    };
                    error!("{}", err);
                    err
                })?;
        }

        // Install the record/replay interceptor for both directions (host imports
        // and exports).
        if let Some(rec) = interceptor {
            imports.with_interceptor(rec);
        }

        // Compile (through the cache) + instantiate with the capture-based host
        // imports. `{:#}` prints the full anyhow chain (all contexts + root
        // cause), so an instantiation failure shows e.g. "failed to instantiate
        // module: unknown import GOT.mem::__data_end" instead of just the top
        // wrapper — critical for diagnosing PIC/version-skew deploys.
        let wasm_bytes = Arc::new(wasm_bytes);
        let (module, _cache_hit) = pack_runtime
            .compile_cached(&wasm_bytes)
            .await
            .map_err(|e| {
                let err = ActorRuntimeError::WasmInstantiationFailed {
                    id,
                    detail: format!("{:#}", e),
                };
                error!("{}", err);
                err
            })?;
        let instance = pack_runtime
            .engine()
            .instantiate(&module, imports)
            .await
            .map_err(|e| {
                let err = ActorRuntimeError::WasmInstantiationFailed {
                    id,
                    detail: format!("{:#}", e),
                };
                error!("{}", err);
                err
            })?;
        let mut actor_instance =
            PackInstance::new(name.clone(), instance, actor_store, wasm_bytes.clone());
        usage.set_memory(actor_instance.memory_size());
        actor_instance.usage = usage;
        actor_instance.module = Some(module);

        debug!("PackInstance created successfully");
        debug!(
            "Handler context satisfied imports: {:?}",
            handler_ctx.satisfied_imports
        );

        // Verify interface hash compatibility between actor imports and handler interfaces.
        // This provides O(1) structural compatibility checking using Merkle-tree hashes.
        // Hash mismatches are FATAL - the actor will not start if signatures don't match.
        //
        // PARTIAL INTERFACE MATCHING: An actor may import only a subset of functions
        // from an interface. For example, an actor might import only `log` from
        // `theater:simple/self` which provides `log`, `get-chain`, and `shutdown`.
        // In this case, we compute a subset hash from the handler's functions and
        // compare against the actor's declared interface hash.
        // Decode the static metadata ONCE here (startup) — it is immutable, so
        // we also return it to the runtime to CACHE per-actor (rpc.describe reads
        // the cache; it must never take the execution lock or route through the
        // info loop, else a self-describe deadlocks and the command loop stalls).
        let actor_metadata = match actor_instance.get_metadata_with_hashes().await {
            Ok(metadata) => {
                let actor_import_hashes = &metadata.import_hashes;
                info!(
                    "Verifying interface hashes for actor {} ({} imports)",
                    id,
                    actor_import_hashes.len()
                );

                for actor_import in actor_import_hashes {
                    let interface_name = &actor_import.name;
                    let actor_hash = &actor_import.hash;

                    // Get the function names the actor imports from this interface
                    let actor_function_names =
                        metadata.arena.imported_function_names(interface_name);
                    let function_name_refs: Vec<&str> =
                        actor_function_names.iter().map(|s| s.as_str()).collect();

                    // Find a handler that provides this interface and satisfies all required functions
                    let mut interface_verified = false;
                    let mut last_error: Option<String> = None;

                    for handler in handlers.iter() {
                        // Get the InterfaceImpl objects from the handler
                        let handler_interfaces = handler.interfaces();
                        if let Some(handler_interface) = handler_interfaces
                            .iter()
                            .find(|i| i.name() == interface_name)
                        {
                            // Compute the handler's subset hash for just those functions
                            match handler_interface.hash_subset(&function_name_refs) {
                                Some(subset_hash) => {
                                    if *actor_hash == subset_hash {
                                        info!(
                                            "Interface '{}' hash verified via subset matching (handler: {}, functions: {:?})",
                                            interface_name,
                                            handler.name(),
                                            actor_function_names
                                        );
                                        interface_verified = true;
                                        break;
                                    } else {
                                        // Check if full interface matches (shouldn't happen, but check)
                                        if *actor_hash == handler_interface.hash() {
                                            info!(
                                                "Interface '{}' hash verified (full interface, handler: {})",
                                                interface_name,
                                                handler.name()
                                            );
                                            interface_verified = true;
                                            break;
                                        }

                                        // Hash mismatch - record error but try other handlers
                                        last_error = Some(format!(
                                            "Interface hash mismatch for '{}' (handler: {}). \
                                            The actor's function signatures don't match the handler's implementation. \
                                            Actor imports functions: {:?}. \
                                            Actor hash: {}, Handler subset hash: {}",
                                            interface_name,
                                            handler.name(),
                                            actor_function_names,
                                            hex::encode(actor_hash.as_bytes()),
                                            hex::encode(subset_hash.as_bytes())
                                        ));
                                    }
                                }
                                None => {
                                    // Handler is missing some functions - try other handlers
                                    debug!(
                                        "Handler '{}' is missing function(s) for interface '{}'. \
                                        Actor imports: {:?}. Checking other handlers.",
                                        handler.name(),
                                        interface_name,
                                        actor_function_names
                                    );
                                }
                            }
                        }
                    }

                    if !interface_verified {
                        // A `last_error` means a handler matched the interface by
                        // name but its hash differed (signature mismatch); its
                        // absence means no handler provides the interface at all.
                        let err = match last_error {
                            Some(detail) => ActorRuntimeError::InterfaceHashMismatch {
                                interface: interface_name.clone(),
                                detail,
                            },
                            None => ActorRuntimeError::NoHandlerForInterface {
                                id,
                                interface: interface_name.clone(),
                            },
                        };
                        error!("{}", err);
                        return Err(err);
                    }
                }

                info!("All interface hashes verified for actor {}", id);
                metadata
            }
            Err(e) => {
                // Actor doesn't have __pack_types metadata - FATAL
                // All Pack actors MUST export __pack_types with interface hashes
                let err = ActorRuntimeError::MissingInterfaceMetadata {
                    id,
                    detail: format!("{:?}", e),
                };
                error!("{}", err);
                return Err(err);
            }
        };

        // Note: Export discovery is now automatic via Pack's embedded __pack_types metadata.
        // No manual export registration is needed.

        // ----------------- Checkpoint Finalize Setup -----------------

        debug!("Ready");

        if !actor_phase_manager.is_phase(ActorPhase::Starting) {
            let curr_phase = actor_phase_manager.get_phase();
            return Err(ActorRuntimeError::ActorPhaseError {
                expected: ActorPhase::Starting,
                found: curr_phase,
                message: "phase error found at setup task Checkpoint Finalize Setup".into(),
            });
        }

        // Put actor_instance in the shared wrapper
        {
            let mut instance_guard = actor_instance_wrapper.write().await;
            *instance_guard = Some(actor_instance);
        }

        // Set up handlers - use the shutdown_controller created earlier
        let handler_tasks = Self::start_handlers(
            handlers,
            &actor_handle,
            &actor_instance_wrapper,
            &mut shutdown_controller,
            &chain,
            &executor,
        )
        .await;

        Ok((shutdown_controller, handler_tasks, actor_metadata))
    }

    /// Start each handler: subscribe it to the actor's chain, call its
    /// `setup()` (so `Handler::init`, its synchronous part, has run when this
    /// returns), and spawn the future that returns, its `run()` loop. The
    /// actor is set Running, and its init called, only after this.
    async fn start_handlers<E: crate::executor::Spawn>(
        handlers: Vec<Box<dyn crate::handler::Handler>>,
        actor_handle: &ActorHandle,
        actor_instance_wrapper: &Arc<RwLock<Option<PackInstance>>>,
        shutdown_controller: &mut ShutdownController,
        chain: &Arc<RwLock<StateChain>>,
        executor: &E,
    ) -> Vec<E::Handle> {
        let mut handler_tasks: Vec<E::Handle> = vec![];
        debug!("Setting up {} handlers", handlers.len());
        for mut handler in handlers {
            let handler_name = handler.name().to_string();
            debug!("Spawning task for handler: {}", handler_name);
            let actor_handle = actor_handle.clone();
            let actor_instance = actor_instance_wrapper.clone();
            let shutdown_receiver = shutdown_controller.subscribe();
            // Per-handler chain subscription: a small mpsc whose sender is
            // registered on the chain before the handler task starts.
            // Most handlers ignore the receiver; replay handler reads it
            // for streaming hash verification.
            let (handler_event_tx, event_rx) =
                tokio::sync::mpsc::channel::<(crate::TheaterId, crate::chain::ChainEvent)>(1024);
            {
                let mut chain_guard = chain.write().await;
                chain_guard.add_subscriber(handler_event_tx);
            }
            // Call setup() here, not inside the task: its synchronous part (a
            // handler storing its actor handle, say) then runs before the actor
            // is Running and its init can call in. Spawned, it waited for the
            // task's first poll, which on a single worker can come after init
            // has started (edb7ad4d: the timer's set-interval found no handle).
            let setup = handler.setup(actor_handle, actor_instance, shutdown_receiver, event_rx);
            let handler_task = executor.spawn(Box::pin(async move {
                // the handler lives as long as its setup future, as before
                let _handler = handler;
                debug!("Handler task running: {}", handler_name);
                if let Err(e) = setup.await {
                    error!("Handler '{}' setup() failed: {:?}", handler_name, e);
                } else {
                    debug!("Handler '{}' setup() completed", handler_name);
                }
            }));
            handler_tasks.push(handler_task);
        }
        handler_tasks
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn start<E: crate::executor::Spawn>(
        id: TheaterId,
        name: String,
        wasm_bytes: Vec<u8>,
        pack_runtime: Arc<CachingPackRuntime>,
        chain: Arc<RwLock<StateChain>>,
        handler_registry: HandlerRegistry,
        theater_tx: UnboundedSender<TheaterCommand>,
        operation_rx: Receiver<ActorOperation>,
        operation_tx: Sender<ActorOperation>,
        info_rx: Receiver<ActorInfo>,
        info_tx: Sender<ActorInfo>,
        control_rx: Receiver<ActorControl>,
        control_tx: Sender<ActorControl>,
        executor: E,
        usage: Arc<crate::actor::usage::UsageCounters>,
        setup_result_tx: Option<
            tokio::sync::oneshot::Sender<Result<MetadataWithHashes, ActorRuntimeError>>,
        >,
    ) {
        info!("Actor runtime starting communication loops");
        let actor_phase_manager = ActorPhaseManager::new();

        // These will be set once setup completes
        let actor_instance_wrapper: Arc<RwLock<Option<PackInstance>>> = Arc::new(RwLock::new(None));
        let handler_tasks: Arc<RwLock<Vec<E::Handle>>> = Arc::new(RwLock::new(vec![]));
        let handlers_shutdown_controller: Arc<RwLock<Option<ShutdownController>>> =
            Arc::new(RwLock::new(None));
        let operation_rx = operation_rx;
        let info_rx = info_rx;
        let mut control_rx = control_rx;

        let mut setup_handle = {
            let actor_instance_wrapper = actor_instance_wrapper.clone();
            let actor_phase_manager = actor_phase_manager.clone();
            let name = name.clone();
            let theater_tx = theater_tx.clone();
            let handler_tasks = handler_tasks.clone();
            let handlers_shutdown_controller = handlers_shutdown_controller.clone();
            let executor_for_build = executor.clone();

            executor.spawn(Box::pin(async move {
                match Self::build_actor_resources(
                    id,
                    name,
                    wasm_bytes,
                    pack_runtime,
                    chain,
                    handler_registry,
                    theater_tx,
                    operation_tx,
                    info_tx,
                    control_tx,
                    actor_phase_manager.clone(),
                    actor_instance_wrapper,
                    executor_for_build,
                    usage,
                )
                .await
                {
                    Ok((shutdown_controller, handlers, metadata)) => {
                        {
                            let mut handler_tasks_guard = handler_tasks.write().await;
                            *handler_tasks_guard = handlers;
                        }
                        {
                            let mut shutdown_controller_guard =
                                handlers_shutdown_controller.write().await;
                            *shutdown_controller_guard = Some(shutdown_controller);
                        }

                        actor_phase_manager.set_phase(ActorPhase::Running);
                        info!("Actor setup complete, now running");

                        // Signal success to spawn_actor, handing back the decoded
                        // metadata for the runtime to cache (rpc.describe source).
                        if let Some(tx) = setup_result_tx {
                            let _ = tx.send(Ok(metadata));
                        }
                    }
                    Err(e) => {
                        error!("Failed to set up actor runtime: {}", e);
                        // Set phase to ShuttingDown so operation_loop and other loops can exit
                        actor_phase_manager.set_phase(ActorPhase::ShuttingDown);

                        // Signal failure to spawn_actor with the structured error
                        // (Display is unchanged; the variant now survives the channel).
                        if let Some(tx) = setup_result_tx {
                            let _ = tx.send(Err(e));
                        }
                    }
                }
            }))
        };

        let mut info_handle = {
            let actor_instance_wrapper = actor_instance_wrapper.clone();
            let actor_phase_manager = actor_phase_manager.clone();
            let theater_tx = theater_tx.clone();

            executor.spawn(Box::pin(Self::info_loop(
                info_rx,
                actor_instance_wrapper,
                theater_tx,
                actor_phase_manager,
            )))
        };

        let mut operation_handle = {
            let actor_instance_wrapper = actor_instance_wrapper.clone();
            let theater_tx = theater_tx.clone();
            let actor_phase_manager = actor_phase_manager.clone();

            executor.spawn(Box::pin(Self::operation_loop(
                operation_rx,
                actor_instance_wrapper,
                theater_tx,
                actor_phase_manager,
            )))
        };

        while let Some(control) = control_rx.recv().await {
            info!("Received control command: {:?}", control);
            match control {
                ActorControl::Shutdown { response_tx } => {
                    info!("Shutdown requested");
                    actor_phase_manager.set_phase(ActorPhase::ShuttingDown);

                    // Signal handlers FIRST so they can cancel any blocking operations
                    // (e.g., TCP receive() calls that are waiting for data). Bounded:
                    // the actor task owns its whole teardown deadline, and a wedged
                    // handler that never acks must not hang it — so cap the wait. A
                    // handler acks automatically on drop, so this only bites a truly
                    // stuck one, whose task is abandoned when this task exits.
                    match handlers_shutdown_controller.write().await.take() {
                        Some(controller) => {
                            if tokio::time::timeout(
                                std::time::Duration::from_secs(5),
                                controller.signal_shutdown(ShutdownType::Graceful),
                            )
                            .await
                            .is_err()
                            {
                                error!("Handler shutdown did not complete within 5s - proceeding");
                            }
                        }
                        None => {
                            warn!("No handlers shutdown controller found");
                        }
                    }
                    info!("Signaled shutdown to handlers");

                    info!("Waiting for operation and info loops to finish");

                    // Wait for each individually to identify which one hangs
                    let _op_result = tokio::select! {
                        r = &mut operation_handle => {
                            info!("Operation loop exited: {:?}", r.is_ok());
                            r
                        }
                        _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {
                            error!("Operation loop did not exit within 5s - aborting");
                            operation_handle.abort();
                            operation_handle.await
                        }
                    };

                    let _info_result = tokio::select! {
                        r = &mut info_handle => {
                            info!("Info loop exited: {:?}", r.is_ok());
                            r
                        }
                        _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {
                            error!("Info loop did not exit within 2s - aborting");
                            info_handle.abort();
                            info_handle.await
                        }
                    };

                    let _setup_result = tokio::select! {
                        r = &mut setup_handle => {
                            info!("Setup loop exited: {:?}", r.is_ok());
                            r
                        }
                        _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {
                            error!("Setup loop did not exit within 2s - aborting");
                            setup_handle.abort();
                            setup_handle.await
                        }
                    };

                    info!("All loops have exited");

                    // The confirmation is a oneshot; a fire-and-forget caller
                    // (e.g. the runtime-wide drain) drops the receiver without
                    // awaiting, so the send "fails" with the unsent value
                    // (`Ok(())`) — benign, not an error. Shutdown is done either
                    // way.
                    if response_tx.send(Ok(())).is_err() {
                        debug!(
                            "shutdown confirmation receiver already gone (caller did not await)"
                        );
                    }

                    debug!("Shutdown confirmation sent, exiting control loop");
                    break;
                }
                ActorControl::Terminate { response_tx } => {
                    info!("Terminate requested");
                    // Abort info and operation loops
                    operation_handle.abort();
                    info_handle.abort();
                    setup_handle.abort();
                    match handlers_shutdown_controller.write().await.take() {
                        Some(controller) => {
                            controller.signal_shutdown(ShutdownType::Force).await;
                        }
                        None => {
                            warn!("No handlers shutdown controller found");
                        }
                    }
                    // Same as the graceful path: a fire-and-forget caller may
                    // have dropped the receiver — the unsent `Ok(())` is benign.
                    if response_tx.send(Ok(())).is_err() {
                        debug!(
                            "terminate confirmation receiver already gone (caller did not await)"
                        );
                    }
                    break;
                }
                ActorControl::Pause { response_tx } => {
                    if actor_phase_manager.is_phase(ActorPhase::ShuttingDown) {
                        let _ = response_tx.send(Err(ActorError::ShuttingDown));
                    } else if let Some(failed) = actor_phase_manager.failure() {
                        let _ = response_tx.send(Err(failed));
                    } else {
                        actor_phase_manager.set_phase(ActorPhase::Paused);
                        let _ = response_tx.send(Ok(()));
                    }
                }
                ActorControl::Resume { response_tx } => match actor_phase_manager.get_phase() {
                    ActorPhase::Starting | ActorPhase::Running => {
                        let _ = response_tx.send(Err(ActorError::NotPaused));
                    }
                    ActorPhase::ShuttingDown => {
                        let _ = response_tx.send(Err(ActorError::ShuttingDown));
                    }
                    ActorPhase::Failed => {
                        let _ = response_tx.send(Err(actor_phase_manager
                            .failure()
                            .unwrap_or(ActorError::ShuttingDown)));
                    }
                    ActorPhase::Paused => {
                        actor_phase_manager.set_phase(ActorPhase::Running);
                        let _ = response_tx.send(Ok(()));
                    }
                },
            }
        }

        // Gonna have to send the shutdown signal to all our handlers / respond to the shutdown
        // request

        info!("Actor runtime communication loop exiting, performing cleanup");

        // If any handlers are still running, abort them
        let handler_tasks = handler_tasks.read().await;
        for handle in handler_tasks.iter() {
            if !handle.is_finished() {
                info!("Aborting handler task");
                handle.abort();
            }
        }

        // Self-report: the task has finished its own bounded teardown (loops
        // stopped, handlers signalled, resources released). This is the single
        // signal the runtime keys the terminal event + fate cascade off, for
        // every death path (stop / kill / crash / self-exit).
        let _ = theater_tx.send(TheaterCommand::ActorShutdownComplete { actor_id: id });

        info!("Actor runtime cleanup complete");
    }

    async fn operation_loop(
        mut operation_rx: Receiver<ActorOperation>,
        actor_instance_wrapper: Arc<RwLock<Option<PackInstance>>>,
        theater_tx: UnboundedSender<TheaterCommand>,
        actor_phase_manager: ActorPhaseManager,
    ) {
        // Wait for actor to be ready or fail during setup
        if !actor_phase_manager.wait_for_ready_or_shutdown().await {
            // Actor setup failed - exit immediately
            debug!("Actor setup failed, operation_loop exiting");
            return;
        }

        loop {
            tokio::select! {
                biased;

                _ = actor_phase_manager.wait_for_phase(ActorPhase::ShuttingDown) => {
                    break;
                }

                _ = actor_phase_manager.wait_for_phase(ActorPhase::Paused) => {
                    actor_phase_manager.wait_while_paused().await;
                }

                Some(op) = operation_rx.recv() => {
                    Self::process_operation(
                        op, &actor_instance_wrapper, &theater_tx, actor_phase_manager.clone()
                    ).await
                }

                else => break,
            }
        }

        // Calls still queued on a failed actor hear why. (Otherwise dropping
        // them says the channel closed.)
        if let Some(failed) = actor_phase_manager.failure() {
            operation_rx.close();
            while let Ok(ActorOperation::CallFunctionPack { response_tx, .. }) =
                operation_rx.try_recv()
            {
                let _ = response_tx.send(Err(failed.clone()));
            }
        }
    }

    async fn process_operation(
        op: ActorOperation,
        actor_instance_wrapper: &Arc<RwLock<Option<PackInstance>>>,
        theater_tx: &UnboundedSender<TheaterCommand>,
        actor_phase_manager: ActorPhaseManager,
    ) {
        match op {
            ActorOperation::CallFunctionPack {
                name,
                params,
                response_tx,
            } => {
                if let Some(failed) = actor_phase_manager.failure() {
                    let _ = response_tx.send(Err(failed));
                    return;
                }
                info!("Processing pack function call: {}", name);
                let mut actor_instance_guard = actor_instance_wrapper.write().await;
                let actor_instance = match &mut *actor_instance_guard {
                    Some(instance) => instance,
                    None => {
                        let err = ActorRuntimeError::ActorInstanceNotFound {
                            message: "Actor instance not found".to_string(),
                        };

                        let _ = theater_tx.send(TheaterCommand::ActorRuntimeError { error: err });

                        let actor_err =
                            ActorError::UnexpectedError("Actor instance not found".to_string());

                        if let Err(e) = response_tx.send(Err(actor_err)) {
                            error!(
                                "Failed to send function call error response for operation '{}': {:?}",
                                name, e
                            );
                        }
                        return;
                    }
                };
                match Self::execute_call_pack(actor_instance, &name, params, theater_tx).await {
                    Ok(result) => {
                        if let Err(e) = response_tx.send(Ok(result)) {
                            error!(
                                "Failed to send function call response for operation '{}': {:?}",
                                name, e
                            );
                        }
                    }
                    Err(actor_error) => {
                        // Three outcomes are answers to the caller, and the actor keeps
                        // running: it has no such export (0278), it answered err
                        // (0279), or it couldn't read the arguments. Init is the
                        // exception: an actor whose init answers err doesn't start.
                        let answered = match &actor_error {
                            ActorError::FunctionNotFound(_) => true,
                            ActorError::Returned(_) | ActorError::SerializationError => {
                                name != INIT_EXPORT
                            }
                            _ => false,
                        };
                        if answered {
                            info!("'{}' answers its caller: {}", name, actor_error);
                        } else {
                            error!("Operation '{}' failed with error: {}", name, actor_error);
                            // Before the caller hears, so nobody who has heard can
                            // find the actor still running.
                            Self::fail(
                                &actor_phase_manager,
                                theater_tx,
                                actor_instance,
                                &actor_error,
                            );
                        }
                        if let Err(e) = response_tx.send(Err(actor_error)) {
                            error!("Failed to send '{}''s error to its caller: {:?}", name, e);
                        }
                    }
                }
            }
        }
    }

    /// The actor trapped, or its init answered err: nothing runs in it again,
    /// and the runtime ends it with this error as the reason, which is how its
    /// supervisor hears.
    fn fail(
        actor_phase_manager: &ActorPhaseManager,
        theater_tx: &UnboundedSender<TheaterCommand>,
        instance: &PackInstance,
        error: &ActorError,
    ) {
        actor_phase_manager.fail(error.to_string());
        let id = instance.id();
        match instance.memory() {
            Ok(memory) => {
                let _ = theater_tx.send(TheaterCommand::ActorMemory {
                    actor_id: id,
                    memory,
                });
            }
            Err(e) => warn!("No memory kept of {}: {:#}", id, e),
        }
        let _ = theater_tx.send(TheaterCommand::ActorError {
            actor_id: id,
            error: error.clone(),
        });
    }

    async fn info_loop(
        mut info_rx: Receiver<ActorInfo>,
        actor_instance_wrapper: Arc<RwLock<Option<PackInstance>>>,
        theater_tx: UnboundedSender<TheaterCommand>,
        actor_phase_manager: ActorPhaseManager,
    ) {
        // Handle info requests
        loop {
            tokio::select! {
                    biased;

                    _ = actor_phase_manager.wait_for_phase(ActorPhase::ShuttingDown) => {
                        break;
                    }

                    Some(info) = info_rx.recv() => {
                        info!("Received info request: {:?}", info);
                        match info {
                    ActorInfo::GetStatus { response_tx } => {
                        let status = actor_phase_manager.get_phase().to_string();

                        if let Err(e) = response_tx.send(Ok(status)) {
                            error!("Failed to send status response: {:?}", e);
                        }
                    }
                    ActorInfo::GetState { response_tx } => {
                        // State lives inside the module now. Inspect it by calling
                        // the actor's optional `theater:simple/actor.get-state`
                        // export (has_export-gated, like the other optional actor
                        // exports); an actor that doesn't export it is opaque and
                        // reports unit. A failed actor is not run, not even for
                        // this: it answers why it failed.
                        let mut guard = actor_instance_wrapper.write().await;
                        if let Some(failed) = actor_phase_manager.failure() {
                            let _ = response_tx.send(Err(failed));
                            continue;
                        }
                        match &mut *guard {
                            Some(instance) => {
                                let has_get_state = instance
                                    .has_export("theater:simple/actor", "get-state")
                                    .await
                                    .unwrap_or(false);
                                let state = if has_get_state {
                                    match instance
                                        .call_value(
                                            "theater:simple/actor.get-state",
                                            &Value::Tuple(vec![]),
                                        )
                                        .await
                                    {
                                        Ok(v) => v,
                                        // A trap here ends the actor like any other.
                                        Err(e) if instance.trapped().is_some() => {
                                            let error = ActorError::Panicked(format!("{e:#}"));
                                            error!("get-state trapped: {}", error);
                                            Self::fail(
                                                &actor_phase_manager,
                                                &theater_tx,
                                                instance,
                                                &error,
                                            );
                                            let _ = response_tx.send(Err(error));
                                            continue;
                                        }
                                        Err(e) => {
                                            error!("get-state export failed: {:#}", e);
                                            Value::Tuple(vec![])
                                        }
                                    }
                                } else {
                                    // Opaque: actor exposes no get-state export.
                                    Value::Tuple(vec![])
                                };
                                if let Err(e) = response_tx.send(Ok(state)) {
                                    error!("Failed to send state response: {:?}", e);
                                }
                            }
                            None => {
                                let err =
                                    ActorError::UnexpectedError("Actor instance not found".to_string());
                                if let Err(e) = response_tx.send(Err(err)) {
                                    error!("Failed to send state error response: {:?}", e);
                                }
                            }
                        }
                    }
                    ActorInfo::GetExportHashes { response_tx } => {
                        match &mut *actor_instance_wrapper.write().await {
                            Some(instance) => {
                                match instance.get_export_hashes().await {
                                    Ok(hashes) => {
                                        if let Err(e) = response_tx.send(Ok(hashes)) {
                                            error!("Failed to send export hashes response: {:?}", e);
                                        }
                                    }
                                    Err(e) => {
                                        let err = ActorError::UnexpectedError(format!(
                                            "Failed to get export hashes: {}",
                                            e
                                        ));
                                        if let Err(e) = response_tx.send(Err(err)) {
                                            error!("Failed to send export hashes error response: {:?}", e);
                                        }
                                    }
                                }
                            }
                            None => {
                                let err = ActorError::UnexpectedError("Actor instance not found".to_string());
                                if let Err(e) = response_tx.send(Err(err)) {
                                    error!("Failed to send export hashes error response: {:?}", e);
                                }
                            }
                        }
                    }
                }  // close match info
            }  // close Some(info) branch

                    else => break,
                } // close select!
        }
    }

    /// Execute a function call using Pack-native Value encoding.
    ///
    /// Decodes params from Pack ABI bytes to a structured `Value`,
    /// then calls `call_function_with_value` which preserves type information.
    async fn execute_call_pack(
        actor_instance: &mut PackInstance,
        name: &String,
        params: Vec<u8>,
        _theater_tx: &mpsc::UnboundedSender<TheaterCommand>,
    ) -> Result<Vec<u8>, ActorError> {
        debug!("Executing pack call to function '{}'", name);

        let params_value = crate::pack_bridge::decode_value(&params).map_err(|e| {
            error!("Failed to decode pack params: {}", e);
            ActorError::SerializationError
        })?;

        actor_instance
            .actor_store
            .record_event(ChainEventData {
                event_type: "wasm".to_string(),
                data: WasmEventData::WasmCall {
                    function_name: name.clone(),
                    params: params_value.clone(),
                }
                .into(),
            })
            .await;

        let started = std::time::Instant::now();
        let call_result = actor_instance
            .call_function_with_value(name, params_value)
            .await;
        actor_instance
            .usage
            .record_call(started.elapsed(), actor_instance.memory_size());

        let results = match call_result {
            Ok(result) => {
                let response_value = if result.is_empty() {
                    Value::Tuple(vec![])
                } else {
                    crate::pack_bridge::decode_value(&result).unwrap_or(Value::Tuple(vec![]))
                };
                actor_instance
                    .actor_store
                    .record_event(ChainEventData {
                        event_type: "wasm".to_string(),
                        data: WasmEventData::WasmResult {
                            function_name: name.clone(),
                            response: response_value,
                        }
                        .into(),
                    })
                    .await;
                result
            }
            Err(e) => {
                let event = actor_instance
                    .actor_store
                    .record_event(ChainEventData {
                        event_type: "wasm".to_string(),
                        data: WasmEventData::WasmError {
                            function_name: name.clone(),
                            message: format!("{:#}", e),
                        }
                        .into(),
                    })
                    .await;

                // The export returned err: its answer, recorded above like any
                // error, and handed back as Returned so the caller gets it and the
                // actor isn't failed for it (0279). A trap stays Internal.
                if let Some(guest) = e.downcast_ref::<crate::pack_bridge::GuestErr>() {
                    info!("Function '{}' returned err: {}", name, guest);
                    return Err(ActorError::Returned(guest.0.clone()));
                }
                if let Some(CallError::Engine(EngineError::ExportNotFound(_))) =
                    e.downcast_ref::<CallError>()
                {
                    return Err(ActorError::FunctionNotFound(name.clone()));
                }
                error!("Failed to execute function '{}': {:#}", name, e);
                return Err(ActorError::Internal(event));
            }
        };

        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::{BoxedTask, Spawn, TaskError};
    use crate::handler::{Handler, SharedActorInstance};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::task::{Context, Poll};

    /// An executor that keeps what it is given and never runs it: a single
    /// worker busy elsewhere, at its worst.
    #[derive(Clone, Default)]
    struct NeverPolls(Arc<Mutex<Vec<BoxedTask>>>);

    struct Held;

    impl Future for Held {
        type Output = std::result::Result<(), TaskError>;
        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
            Poll::Pending
        }
    }

    impl SpawnedTask for Held {
        fn abort(&self) {}
        fn is_finished(&self) -> bool {
            false
        }
    }

    impl Spawn for NeverPolls {
        type Handle = Held;
        fn spawn(&self, task: BoxedTask) -> Held {
            self.0.lock().unwrap().push(task);
            Held
        }
    }

    /// A handler whose `init` records that it ran, as the timer's stores the
    /// actor handle its set-interval needs.
    struct Records(Arc<AtomicBool>);

    impl Handler for Records {
        fn create_instance(
            &self,
            _: Option<&crate::config::actor_manifest::HandlerConfig>,
        ) -> Box<dyn Handler> {
            Box::new(Records(self.0.clone()))
        }
        fn init(&mut self, _: ActorHandle, _: SharedActorInstance) {
            self.0.store(true, Ordering::SeqCst);
        }
        fn name(&self) -> &str {
            "records"
        }
        fn imports(&self) -> Option<Vec<String>> {
            None
        }
        fn exports(&self) -> Option<Vec<String>> {
            None
        }
    }

    /// edb7ad4d: every handler's `init` has run when its actor's handlers are
    /// started, even if the executor never gets to their tasks. Spawned whole,
    /// `setup()` waited for its task's first poll, which on a single worker
    /// could come after the actor's init had already called the handler.
    #[tokio::test(flavor = "current_thread")]
    async fn handler_init_runs_before_start_handlers_returns() {
        let ran = Arc::new(AtomicBool::new(false));
        let (op_tx, _op_rx) = mpsc::channel(4);
        let (info_tx, _info_rx) = mpsc::channel(4);
        let (ctrl_tx, _ctrl_rx) = mpsc::channel(4);
        let handle = ActorHandle::new(op_tx, info_tx, ctrl_tx);
        let instance: Arc<RwLock<Option<PackInstance>>> = Arc::new(RwLock::new(None));
        let mut shutdown = ShutdownController::new();
        let chain = Arc::new(RwLock::new(StateChain::new(TheaterId::generate())));
        let executor = NeverPolls::default();

        let tasks = ActorRuntime::start_handlers(
            vec![Box::new(Records(ran.clone()))],
            &handle,
            &instance,
            &mut shutdown,
            &chain,
            &executor,
        )
        .await;

        assert_eq!(tasks.len(), 1);
        assert_eq!(executor.0.lock().unwrap().len(), 1, "its run() is spawned");
        assert!(
            ran.load(Ordering::SeqCst),
            "the handler's init hadn't run, though the actor would be Running"
        );
    }
}
