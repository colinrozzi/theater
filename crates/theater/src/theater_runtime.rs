//! # Theater Runtime
//!
//! The `theater_runtime` module implements the core runtime environment for the Theater
//! actor system. It manages actor lifecycle, message passing, and event handling across
//! the entire system.

use crate::actor::handle::ActorHandle;
use crate::actor::runtime::{ActorRuntime, ActorRuntimeError};
use crate::actor::types::{ActorControl, ActorError, ActorInfo, ActorOperation};
use crate::chain::ChainEvent;
use crate::config::inheritance::HandlerPermissionPolicy;
use crate::config::permissions::HandlerPermission;
use crate::handler::HandlerRegistry;
use crate::id::TheaterId;
use crate::messages::{
    ActorGrants, ActorMessage, ActorStatus, ActorTreeRow, SubscribeReply, TheaterCommand,
};
use crate::messages::{ChannelId, ChannelParticipant};
use crate::pack_bridge::{CachingPackRuntime, MetadataWithHashes, Value};
use crate::post_mortem::{PostMortem, PostMortems};
use crate::replay::ReplayHandler;
use crate::shutdown::{ShutdownController, ShutdownType};
use crate::utils::ResourceCache;
use crate::Result;
use crate::{ManifestConfig, StateChain};
use crate::{SpawnError, TheaterRuntimeError};
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::Sender;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::RwLock;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, info, warn};

/// How long `actor.init` may run before the runtime starts emitting periodic
/// "init has not returned" warnings.
///
/// A self-contained composite can pass every load-time check
/// (`assert_self_contained`) yet spin or thrash in its packr entry path — the
/// `composite_abi` decode of the init arg, or the first bundled-allocator
/// growth — *before* any guest code runs, with no trap and no logs. wasmtime is
/// configured here without fuel/epoch, so the runtime cannot interrupt such a
/// loop; this watchdog at least makes the hang **legible** (a loud, periodic
/// warning naming the spinning actor) instead of the actor silently never
/// becoming ready. It does not change init's success/failure semantics.
const INIT_WATCHDOG_WARN_INTERVAL: Duration = Duration::from_secs(30);

/// # TheaterRuntime
///
/// The central runtime for the Theater actor system, responsible for managing actors and their lifecycles.
///
/// ## Purpose
///
/// TheaterRuntime is the core component that coordinates actors within the Theater system.
/// It handles actor creation, destruction, communication, and provides the foundation for
/// the actor supervision system. The runtime also manages channels for communication between
/// actors and external systems.
///
/// ## Example
///
/// ```rust,no_run
/// use std::sync::Arc;
/// use theater::theater_runtime::TheaterRuntime;
/// use theater::handler::HandlerRegistry;
/// use theater::messages::TheaterCommand;
/// use theater::utils::ResourceCache;
/// use tokio::sync::mpsc;
/// use anyhow::Result;
///
/// async fn example() -> Result<()> {
///     // Create channels for theater commands
///     let (theater_tx, theater_rx) = mpsc::unbounded_channel();
///
///     // Initialize the runtime
///     let mut runtime = TheaterRuntime::new(
///         theater_tx.clone(),
///         theater_rx,
///         HandlerRegistry::new(),
///         Arc::new(ResourceCache::new()),
///         theater_native::TokioSpawn,
///     ).await?;
///
///     // Start a background task to run the runtime
///     let runtime_handle = tokio::spawn(async move {
///         runtime.run().await
///     });
///
///     // Use the theater_tx to send commands to the runtime
///     // ...
///
///     Ok(())
/// }
/// ```
///
/// ## Safety
///
/// TheaterRuntime provides a safe interface to the WebAssembly actors. All potentially unsafe
/// operations involving WebAssembly execution are handled in the ActorRuntime and ActorExecutor
/// components with appropriate checks and validations.
///
/// ## Security
///
/// TheaterRuntime enforces sandbox boundaries for actors, preventing unauthorized
/// access to system resources. Each actor runs in an isolated WebAssembly environment with
/// controlled capabilities defined in its manifest.
///
/// ## Implementation Notes
///
/// The runtime uses a command-based architecture where all operations are sent as messages
/// through channels. This allows for asynchronous processing and helps maintain isolation
/// between components.
pub struct TheaterRuntime<E: crate::executor::Spawn> {
    /// Map of active actors indexed by their ID. The runtime tracks only its
    /// flat set of live actors — supervision (parenthood, view-scope, the
    /// stop-children cascade) is owned by the supervisor handler, which knows
    /// its own direct children.
    actors: HashMap<TheaterId, ActorProcess<E>>,
    /// Map of chains index by actor ID
    chains: HashMap<TheaterId, Arc<RwLock<StateChain>>>,
    /// Runtime-wide spawn-notification subscribers. Every actor spawned
    /// anywhere is delivered to each as `(id, name, parent-id)`. Backs
    /// `theater:simple/runtime.subscribe-to-spawns`.
    spawn_subscribers: Vec<Sender<ActorTreeRow>>,
    /// Sender for commands to the runtime
    theater_tx: UnboundedSender<TheaterCommand>,
    /// Receiver for commands to the runtime
    theater_rx: UnboundedReceiver<TheaterCommand>,
    /// Map of active communication channels
    channels: HashMap<ChannelId, HashSet<ChannelParticipant>>,
    /// Shared async runtime for WASM execution, with the engine-scoped
    /// module compile cache.
    ///
    /// Wraps one `wasmtime::Engine`. Shared across every actor so the
    /// compile cache hits across spawns (`wasmtime::Module` is
    /// engine-scoped — a per-spawn Engine would defeat the cache).
    /// The underlying `AsyncRuntime::new()` configures
    /// `async_support + multi_memory` only; no per-actor fuel, epoch, or
    /// interrupt setup that would justify isolation, so a singleton is
    /// safe.
    pack_runtime: Arc<CachingPackRuntime>,
    /// Shared URL→bytes cache. Consulted on every wasm-resolve in the
    /// runtime's own entry points (callers of [`Self::resource_cache`] for
    /// top-level start paths like the CLI's `theater spawn`). The supervisor
    /// host fn uses its own clone of
    /// the same `Arc<ResourceCache>` so a single process has exactly
    /// one cache regardless of which entry point a spawn comes from.
    /// Opt-in per child manifest via `static_package = true`.
    resource_cache: Arc<ResourceCache>,
    /// The spawn capability — how actor loops get put on the substrate. The
    /// runtime is generic over it: native (`TokioSpawn`) today, a browser/embedded
    /// driver tomorrow, chosen at compile time.
    executor: E,
    /// Handler registry
    pub handler_registry: HandlerRegistry,
    /// Global subscribers — receive tagged events from every actor's chain.
    /// Each registered Sender is added (as a tagged subscriber) to every
    /// newly created `StateChain` at spawn time. Useful for top-level
    /// observers (CLI log streaming, embedded debug consoles) that
    /// multiplex events from many actors and need to attribute them.
    global_subscribers: Vec<Sender<(TheaterId, ChainEvent)>>,
    /// The last few actors that panicked (for `GetPostMortem`).
    post_mortems: PostMortems,
}

/// # ActorProcess
///
/// A container for the running actor and its associated channels and metadata.
///
/// ## Purpose
///
/// ActorProcess encapsulates all the runtime information needed to manage a single actor,
/// including communication channels, status information, and relationships to other actors.
///
/// ## Implementation Notes
///
/// The ActorProcess is maintained by the TheaterRuntime and typically not accessed directly
/// by users of the library. It contains internal channels used to communicate with the actor's
/// execution environment.
pub struct ActorProcess<E: crate::executor::Spawn> {
    /// Unique identifier for the actor
    pub actor_id: TheaterId,
    /// Actor Name
    pub name: String,
    /// Task handle for the running actor (the driver's concrete handle type)
    pub process: E::Handle,
    /// Channel for sending messages to the actor
    pub mailbox_tx: mpsc::Sender<ActorMessage>,
    /// Channel for sending operations to the actor
    pub operation_tx: mpsc::Sender<ActorOperation>,
    /// Channel for sending actor information commands
    pub info_tx: mpsc::Sender<ActorInfo>,
    /// Channel for sending control commands to the actor
    pub control_tx: mpsc::Sender<ActorControl>,
    /// Current status of the actor
    pub status: ActorStatus,
    /// Optional actor manifest (for handler configs, replay, etc.)
    pub manifest: Option<ManifestConfig>,
    /// Controller for graceful shutdown
    pub shutdown_controller: ShutdownController,
    /// The actor's decoded static Pact metadata, cached at instantiation so
    /// `rpc.describe` (via `GetActorMetadata`) can serve it WITHOUT taking the
    /// actor's execution lock or routing through the info loop — which would
    /// deadlock a self-describe and stall the central command loop.
    pub metadata: std::sync::Arc<MetadataWithHashes>,
    /// The actor's effective permissions: its spawner's set narrowed by its
    /// manifest policy (root's for an actor the host started). An actor it
    /// spawns starts from this set and can only narrow it.
    pub permissions: HandlerPermission,
    /// The types of the handlers it runs with, in order (for `GetActorGrants`).
    pub handlers: Vec<String>,
    /// Fresh copies of the actor's own handlers, with its configs: the
    /// templates for any actor it spawns, in place of the host's.
    pub child_handlers: HandlerRegistry,
    /// What the actor uses, written by its runtime after each call and read
    /// here for `GetActorUsage` (see [`crate::actor::usage`]).
    pub usage: Arc<crate::actor::usage::UsageCounters>,
    /// Its memory, once it has trapped, on its way to its post-mortem.
    pub memory: Option<Vec<u8>>,
}

/// What [`TheaterRuntime::create_handler_registry_for_manifest`] builds for
/// one actor: the handlers it runs with, copies for its children, and its
/// effective permissions.
struct ActorHandlers {
    registry: HandlerRegistry,
    child_handlers: HandlerRegistry,
    permissions: HandlerPermission,
}

impl<E: crate::executor::Spawn> TheaterRuntime<E> {
    /// Creates a new TheaterRuntime with the given communication channels.
    ///
    /// ## Parameters
    ///
    /// * `theater_tx` - Sender for commands to the runtime
    /// * `theater_rx` - Receiver for commands to the runtime
    ///
    /// ## Returns
    ///
    /// A new TheaterRuntime instance ready to be started.
    ///
    /// ## Example
    ///
    /// ```rust,no_run
    /// # use std::sync::Arc;
    /// # use theater::theater_runtime::TheaterRuntime;
    /// # use theater::handler::HandlerRegistry;
    /// # use theater::messages::TheaterCommand;
    /// # use theater::utils::ResourceCache;
    /// # use tokio::sync::mpsc;
    /// # use anyhow::Result;
    /// #
    /// # async fn example() -> Result<()> {
    /// let (theater_tx, theater_rx) = mpsc::unbounded_channel::<TheaterCommand>();
    /// let runtime = TheaterRuntime::new(
    ///     theater_tx,
    ///     theater_rx,
    ///     HandlerRegistry::new(),
    ///     Arc::new(ResourceCache::new()),
    ///     theater_native::TokioSpawn,
    /// ).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn new(
        theater_tx: UnboundedSender<TheaterCommand>,
        theater_rx: UnboundedReceiver<TheaterCommand>,
        handler_registry: HandlerRegistry,
        resource_cache: Arc<ResourceCache>,
        executor: E,
    ) -> Result<Self> {
        info!("Theater runtime initializing with Composite runtime");
        let pack_runtime = Arc::new(CachingPackRuntime::new());

        Ok(Self {
            theater_tx,
            theater_rx,
            actors: HashMap::new(),
            chains: HashMap::new(),
            spawn_subscribers: Vec::new(),
            channels: HashMap::new(),
            pack_runtime,
            resource_cache,
            executor,
            handler_registry,
            global_subscribers: Vec::new(),
            post_mortems: PostMortems::default(),
        })
    }

    /// The shared URL→bytes cache. Server top-level start, CLI top-level
    /// spawn, and any external caller that constructs a `TheaterCommand`
    /// can clone this to honor a child manifest's `static_package` flag
    /// — the same cache backing the supervisor host fn.
    pub fn resource_cache(&self) -> &Arc<ResourceCache> {
        &self.resource_cache
    }

    /// Register a subscriber that will receive events from every actor.
    ///
    /// The sender is registered on every chain created from this point on.
    /// Existing chains are NOT retroactively updated — for that, use
    /// `TheaterCommand::SubscribeToActor` per actor_id.
    ///
    /// Each chain dispatches to this sender with `.send().await`, so delivery
    /// is strict: nothing is dropped, and a slow reader slows every actor it
    /// watches, which here is every actor. Drain the receiver promptly (or
    /// forward from a drainer task into your own queue).
    pub fn add_global_subscription(&mut self, tx: Sender<(TheaterId, ChainEvent)>) {
        self.global_subscribers.push(tx);
    }

    /// Starts the runtime's main event loop, processing commands until shutdown.
    ///
    /// ## Purpose
    ///
    /// This method runs the main event loop of the runtime, processing commands from
    /// the `theater_rx` channel and dispatching them to the appropriate handlers.
    /// It will continue running until the channel is closed or an error occurs.
    ///
    /// ## Returns
    ///
    /// * `Ok(())` - The runtime has shut down gracefully
    /// * `Err(anyhow::Error)` - An error occurred during runtime execution
    ///
    /// ## Implementation Notes
    ///
    /// This method is typically run in a separate task and should be considered the
    /// main execution context for the runtime. It handles all commands asynchronously
    /// and manages actor lifecycles.
    pub async fn run(&mut self) -> Result<()> {
        info!("Theater runtime starting");

        // A command pulled off the channel that must be handled before the next
        // `recv()`. The auto-exit-on-empty path uses this to avoid dropping a
        // command that is already queued when the actor set momentarily empties
        // (see the `ActorShutdownComplete` arm).
        let mut pending: Option<TheaterCommand> = None;
        loop {
            let cmd = match pending.take() {
                Some(cmd) => cmd,
                None => match self.theater_rx.recv().await {
                    Some(cmd) => cmd,
                    None => break,
                },
            };
            debug!("Runtime received command: {:?}", cmd.to_log());
            match cmd {
                TheaterCommand::GetActorState {
                    actor_id,
                    response_tx,
                } => {
                    debug!("Getting state for actor: {:?}", actor_id);
                    match self.get_actor_state(actor_id).await {
                        Ok(state) => {
                            let _ = response_tx.send(Ok(state));
                        }
                        Err(e) => {
                            let _ = response_tx.send(Err(e));
                        }
                    }
                }
                TheaterCommand::SpawnActor {
                    wasm_bytes,
                    name,
                    manifest,
                    init_state,
                    response_tx,
                    subscription_tx,
                    parent_id,
                } => {
                    let actor_name = name.clone().unwrap_or_else(|| "<unnamed>".to_string());
                    debug!("Processing SpawnActor command for: {}", actor_name);
                    self.spawn_actor(
                        wasm_bytes,
                        name,
                        manifest,
                        init_state,
                        /* call_init = */ true,
                        subscription_tx,
                        parent_id,
                        response_tx,
                    )
                    .await;
                }
                TheaterCommand::SetupActor {
                    wasm_bytes,
                    name,
                    manifest,
                    init_state,
                    response_tx,
                    subscription_tx,
                    parent_id,
                } => {
                    let actor_name = name.clone().unwrap_or_else(|| "<unnamed>".to_string());
                    debug!("Processing SetupActor command for: {}", actor_name);
                    self.spawn_actor(
                        wasm_bytes,
                        name,
                        manifest,
                        init_state,
                        /* call_init = */ false,
                        subscription_tx,
                        parent_id,
                        response_tx,
                    )
                    .await;
                }
                TheaterCommand::StopActor {
                    actor_id,
                    response_tx,
                } => {
                    debug!("Stopping actor (external, graceful): {:?}", actor_id);
                    // Initiate teardown INLINE (fast, &mut self: mark Stopping +
                    // emit the terminal event + signal the actor), but await the
                    // teardown ack OFF the central command loop. Awaiting it here
                    // would block EVERY other command — including other actors'
                    // spawn/init plumbing — for up to STOP_ACK_DEADLINE. That
                    // whole-runtime stall is what wedged the #618 box bump: a
                    // graceful stop during the restart storm froze the shared
                    // command loop, so the hub + chat-web never finished init.
                    // The external caller still waits for teardown via
                    // response_tx (sent from the spawned task AFTER the ack), so
                    // "the port is freed before the caller rebinds" — the whole
                    // point of the #225 await — is preserved; we just stop
                    // serializing every OTHER actor behind one stop.
                    let ack_rx = self
                        .initiate_teardown(
                            actor_id,
                            crate::events::lifecycle::TerminationCause::Stopped,
                            false,
                        )
                        .await;
                    // Detached: named binding (not `let _`) so the handle, which
                    // is itself a future, is dropped-to-detach rather than tripping
                    // the `let_underscore_future` lint — same pattern as the init
                    // task below.
                    let _stop_teardown_task = self.executor.spawn(Box::pin(async move {
                        if let Some(ack_rx) = ack_rx {
                            const STOP_ACK_DEADLINE: std::time::Duration =
                                std::time::Duration::from_secs(8);
                            match tokio::time::timeout(STOP_ACK_DEADLINE, ack_rx).await {
                                Ok(Ok(_)) => {}
                                Ok(Err(_)) => debug!(
                                    "stop {:?}: teardown ack sender dropped (actor already gone)",
                                    actor_id
                                ),
                                Err(_) => warn!(
                                    "stop {:?}: teardown did not ack within {:?}; proceeding",
                                    actor_id, STOP_ACK_DEADLINE
                                ),
                            }
                        }
                        let _ = response_tx.send(Ok(()));
                    }));
                }
                TheaterCommand::TerminateActor {
                    actor_id,
                    response_tx,
                } => {
                    debug!("Terminating actor: {:?}", actor_id);
                    match self.stop_actor(actor_id, ShutdownType::Force).await {
                        Ok(_) => {
                            info!("Actor terminated successfully");
                            let _ = response_tx.send(Ok(()));
                        }
                        Err(e) => {
                            error!("Failed to terminate actor: {}", e);
                            let _ = response_tx.send(Err(e));
                        }
                    }
                }
                TheaterCommand::ShuttingDown { actor_id, data } => {
                    info!(
                        "TheaterCommand::ShuttingDown received for actor: {:?}",
                        actor_id
                    );
                    // A clean, self-driven exit. Record the cause (Completed, with
                    // the actor's final state) and fire the shutdown; the terminal
                    // event + cascade fire when the actor task self-reports
                    // ActorShutdownComplete. No babysitter task — the actor task
                    // drives its own bounded teardown. Anyone who cares about the
                    // outcome reads the terminal chain event (cause + final state).
                    self.initiate_teardown(
                        actor_id,
                        crate::events::lifecycle::TerminationCause::Completed { final_state: data },
                        false,
                    )
                    .await;
                }
                TheaterCommand::ActorShutdownComplete { actor_id } => {
                    info!("ActorShutdownComplete for {:?}, finalizing", actor_id);

                    // The terminal event was already emitted at the stop decision
                    // (initiate_teardown). Here the actor's task has confirmed it
                    // finished tearing down, so we do the mechanical finalization.
                    //
                    // No fate cascade here: relationships (link/monitor) live in
                    // the lifecycle handler, which enacts `StopSelf` by watching
                    // the subject's chain and issuing `PeerTerminated`. Supervision
                    // cascade is the supervisor handler stopping its own children.
                    // The runtime just finalizes the one actor that finished.
                    self.finalize_actor(actor_id);

                    if self.actors.is_empty() {
                        // The actor set is transiently empty, but a reused runtime
                        // (stop the last actor, then immediately spawn the next)
                        // enqueues that next SpawnActor/SetupActor *before* this
                        // completion is processed. Exiting here would drop the
                        // already-queued command and fail its caller with a
                        // `RecvError`. Only auto-exit when the queue is genuinely
                        // drained; otherwise hand the queued command to the next
                        // loop iteration.
                        match self.theater_rx.try_recv() {
                            Ok(next) => pending = Some(next),
                            Err(_) => {
                                info!(
                                    "All actors have shut down and no commands are queued; \
                                     exiting runtime"
                                );
                                break;
                            }
                        }
                    }
                }
                TheaterCommand::ActorError { actor_id, error } => {
                    debug!("Received error event from actor {:?}", actor_id);

                    if let Err(e) = self.handle_actor_error(actor_id, error).await {
                        error!("Failed to handle actor error event: {}", e);
                    }
                }
                TheaterCommand::ActorMemory { actor_id, memory } => {
                    if let Some(proc) = self.actors.get_mut(&actor_id) {
                        proc.memory = Some(memory);
                    }
                }
                TheaterCommand::GetPostMortem {
                    actor_id,
                    response_tx,
                } => {
                    let _ = response_tx.send(self.post_mortems.get(&actor_id).cloned());
                }
                TheaterCommand::ActorRuntimeError { error } => {
                    error!("Theater runtime error: {}", error);
                }
                TheaterCommand::GetActors { response_tx } => {
                    debug!("Getting list of actors");
                    // The runtime no longer retains lineage, so `parent-id` is
                    // always `None` here — the supervisor fills a child's parent
                    // (itself) from its own children set for scoped views.
                    let actor_info: Vec<_> = self
                        .actors
                        .iter()
                        .map(|(id, proc)| (*id, proc.name.clone(), None))
                        .collect();
                    if let Err(e) = response_tx.send(Ok(actor_info)) {
                        error!("Failed to send actor info list: {:?}", e);
                    }
                }
                TheaterCommand::GetActorManifest {
                    actor_id,
                    response_tx,
                } => {
                    debug!("Getting manifest for actor: {:?}", actor_id);
                    if let Some(proc) = self.actors.get(&actor_id) {
                        if let Some(manifest) = proc.manifest.clone() {
                            if let Err(e) = response_tx.send(Ok(manifest)) {
                                error!("Failed to send actor manifest: {:?}", e);
                            }
                        } else {
                            let _ = response_tx.send(Err(anyhow::anyhow!("Actor has no manifest")));
                        }
                    } else {
                        warn!("Actor {:?} not found", actor_id);
                        let _ = response_tx.send(Err(anyhow::anyhow!("Actor not found")));
                    }
                }
                TheaterCommand::GetActorStatus {
                    actor_id,
                    response_tx,
                } => {
                    debug!("Getting status for actor: {:?}", actor_id);
                    let status = self
                        .actors
                        .get(&actor_id)
                        .map(|proc| proc.status.clone())
                        .or_else(|| {
                            let dead = self.post_mortems.get(&actor_id)?;
                            Some(ActorStatus::Stopping(dead.cause.clone()))
                        })
                        .unwrap_or(ActorStatus::Stopping(
                            crate::events::lifecycle::TerminationCause::Stopped,
                        ));
                    if let Err(e) = response_tx.send(Ok(status)) {
                        error!("Failed to send actor status: {:?}", e);
                    }
                }
                TheaterCommand::GetActorGrants {
                    actor_id,
                    response_tx,
                } => {
                    let grants = self.actors.get(&actor_id).map(|proc| ActorGrants {
                        handlers: proc.handlers.clone(),
                        permissions: proc.permissions.clone(),
                    });
                    let _ = response_tx.send(grants);
                }
                TheaterCommand::GetActorUsage {
                    actor_id,
                    response_tx,
                } => {
                    let usage = self.actors.get(&actor_id).map(|proc| proc.usage.snapshot());
                    let _ = response_tx.send(usage);
                }
                TheaterCommand::SubscribeToActor {
                    actor_id,
                    event_tx,
                    response_tx,
                } => {
                    debug!("Subscribing to events for actor: {:?}", actor_id);
                    // Decided here, on the loop that emits the terminal event
                    // (`initiate_teardown`) and removes the chain
                    // (`finalize_actor`), so nothing is missed silently.
                    let reply = match self.actors.get(&actor_id).map(|p| &p.status) {
                        Some(ActorStatus::Stopping(cause)) => {
                            SubscribeReply::AlreadyTerminated(cause.clone())
                        }
                        _ => match self.chains.get(&actor_id) {
                            Some(chain) => {
                                chain.write().await.add_subscriber(event_tx);
                                SubscribeReply::Subscribed
                            }
                            None => {
                                debug!("SubscribeToActor: no chain for {:?}", actor_id);
                                SubscribeReply::NoSuchActor
                            }
                        },
                    };
                    if let Some(tx) = response_tx {
                        let _ = tx.send(reply);
                    }
                }
                TheaterCommand::UnsubscribeFromActor { actor_id, event_tx } => {
                    debug!("Unsubscribing from events for actor: {:?}", actor_id);
                    if let Some(chain) = self.chains.get(&actor_id) {
                        chain.write().await.remove_subscriber(&event_tx);
                    } else {
                        debug!(
                            "UnsubscribeFromActor: no chain for {:?} (actor not running)",
                            actor_id
                        );
                    }
                }
                TheaterCommand::PeerTerminated { actor_id, peer } => {
                    // The handler-driven fate cascade: an actor's linked peer
                    // terminated, so stop the actor with cause PeerKilled.
                    self.initiate_teardown(
                        actor_id,
                        crate::events::lifecycle::TerminationCause::PeerKilled {
                            peer: peer.to_string(),
                        },
                        false,
                    )
                    .await;
                }
                TheaterCommand::SubscribeToSpawns { event_tx } => {
                    debug!("Adding runtime-wide spawn subscriber");
                    self.spawn_subscribers.push(event_tx);
                }
                TheaterCommand::UnsubscribeFromSpawns { event_tx } => {
                    debug!("Removing runtime-wide spawn subscriber");
                    self.spawn_subscribers
                        .retain(|s| !s.same_channel(&event_tx));
                }
                TheaterCommand::NewStore { response_tx } => {
                    debug!("Creating new content store");
                    let store_id = crate::store::ContentStore::new();
                    let _ = response_tx.send(Ok(store_id));
                }
                TheaterCommand::GetActorHandle {
                    actor_id,
                    response_tx,
                } => {
                    debug!("Getting actor handle for: {:?}", actor_id);
                    let handle = self.actors.get(&actor_id).map(|proc| {
                        ActorHandle::new(
                            proc.operation_tx.clone(),
                            proc.info_tx.clone(),
                            proc.control_tx.clone(),
                        )
                    });
                    let _ = response_tx.send(handle);
                }
                TheaterCommand::GetActorExportHashes {
                    actor_id,
                    response_tx,
                } => {
                    debug!("Getting export hashes for actor: {:?}", actor_id);
                    if let Some(proc) = self.actors.get(&actor_id) {
                        let handle = ActorHandle::new(
                            proc.operation_tx.clone(),
                            proc.info_tx.clone(),
                            proc.control_tx.clone(),
                        );
                        // Query the actor for its export hashes
                        match handle.get_export_hashes().await {
                            Ok(hashes) => {
                                let _ = response_tx.send(Some(hashes));
                            }
                            Err(e) => {
                                error!("Failed to get export hashes: {:?}", e);
                                let _ = response_tx.send(None);
                            }
                        }
                    } else {
                        let _ = response_tx.send(None);
                    }
                }
                TheaterCommand::GetActorMetadata {
                    actor_id,
                    response_tx,
                } => {
                    debug!("Getting metadata for actor: {:?}", actor_id);
                    // Served from the per-actor CACHE — no execution lock, no info
                    // loop, no blocking await in this routing loop. Safe even when
                    // the target is the caller mid-host-call (self-describe).
                    let md = self.actors.get(&actor_id).map(|p| Arc::clone(&p.metadata));
                    let _ = response_tx.send(md);
                }
                TheaterCommand::ShutdownRuntime => {
                    // Full-runtime graceful drain. The runtime is lineage-free,
                    // so this is a flat sweep (NOT a cascade): signal the existing
                    // per-actor graceful teardown — ActorControl::Shutdown ->
                    // handler wait_for_shutdown -> TCP close_notify + listener
                    // release — to every live actor, then pump their
                    // ActorShutdownComplete reports until the set empties. The
                    // teardowns run concurrently (each actor is its own task), so
                    // total drain time is ~the slowest single actor, not the sum.
                    // A bounded deadline force-kills any straggler (e.g. an actor
                    // wedged in wasm that never polls its control channel) so
                    // `systemctl stop` cannot hang indefinitely.
                    const DRAIN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

                    let ids: Vec<_> = self.actors.keys().cloned().collect();
                    if ids.is_empty() {
                        info!("Shutdown requested with no live actors; exiting");
                        break;
                    }
                    info!(
                        "Shutdown requested; gracefully draining {} actor(s)",
                        ids.len()
                    );
                    for id in ids {
                        self.initiate_teardown(
                            id,
                            crate::events::lifecycle::TerminationCause::Stopped,
                            /* force = */ false,
                        )
                        .await;
                    }

                    let deadline = tokio::time::sleep(DRAIN_DEADLINE);
                    tokio::pin!(deadline);
                    while !self.actors.is_empty() {
                        tokio::select! {
                            maybe = self.theater_rx.recv() => match maybe {
                                Some(TheaterCommand::ActorShutdownComplete { actor_id }) => {
                                    info!("ActorShutdownComplete for {:?} during drain", actor_id);
                                    self.finalize_actor(actor_id);
                                }
                                Some(other) => {
                                    debug!("Ignoring {} during shutdown drain", other.to_log());
                                }
                                None => break,
                            },
                            _ = &mut deadline => {
                                // Every remaining actor is already in `Stopping`
                                // (we signalled graceful teardown above), so a
                                // second `initiate_teardown` would be a no-op —
                                // the actor task is wedged (e.g. spinning in wasm,
                                // not polling its control channel). Stop waiting
                                // and exit; process teardown reclaims what the
                                // stuck tasks still hold. This bound is what keeps
                                // `systemctl stop` from hanging indefinitely.
                                warn!(
                                    "shutdown drain deadline ({:?}) reached with {} actor(s) still \
                                     draining; abandoning graceful drain and exiting",
                                    DRAIN_DEADLINE,
                                    self.actors.len()
                                );
                                break;
                            }
                        }
                    }
                    info!("Runtime drain complete; exiting");
                    break;
                }
            };
        }
        info!("Theater runtime shutting down");
        Ok(())
    }

    /// Insert an actor into the runtime's flat actor set. The runtime holds no
    /// lineage — parenthood, view-scope, and the stop-children cascade are the
    /// supervisor handler's job.
    fn register_actor(&mut self, process: ActorProcess<E>) {
        self.actors.insert(process.actor_id, process);
    }

    /// Remove an actor from the runtime's flat actor set. Returns the removed
    /// process, if the actor was present.
    fn deregister_actor(&mut self, actor_id: &TheaterId) -> Option<ActorProcess<E>> {
        self.actors.remove(actor_id)
    }

    /// Mechanical finalization of an actor whose task has confirmed teardown
    /// (via [`TheaterCommand::ActorShutdownComplete`]): drop its chain and
    /// registration, and remove it from any channels — pruning channels it was
    /// the last participant in. The terminal event was already emitted at the
    /// stop decision ([`Self::initiate_teardown`]); this is only bookkeeping.
    fn finalize_actor(&mut self, actor_id: TheaterId) {
        self.chains.remove(&actor_id);
        self.deregister_actor(&actor_id);

        let id_for_channels = ChannelParticipant::Actor(actor_id);
        let mut channels_to_remove = Vec::new();
        for (channel_id, participants) in self.channels.iter_mut() {
            if participants.remove(&id_for_channels) && participants.is_empty() {
                channels_to_remove.push(channel_id.clone());
            }
        }
        for channel_id in channels_to_remove {
            self.channels.remove(&channel_id);
        }
    }

    /// Spawns a new actor from WASM bytes.
    ///
    /// ## Parameters
    ///
    /// * `wasm_bytes` - The WASM module bytes to instantiate
    /// * `name` - Optional actor name for debugging/logging
    /// * `manifest` - Optional manifest for handler configs, replay settings, etc.
    /// * `supervisor_tx` - Optional channel for supervisor to receive lifecycle events
    /// * `subscription_tx` - Optional channel to subscribe to all actor events
    ///
    /// ## Returns
    ///
    /// * `Ok(TheaterId)` - The ID of the newly spawned actor
    /// * `Err(anyhow::Error)` - An error occurred during actor spawn
    ///
    /// ## Implementation Notes
    ///
    /// This method handles the entire process of spawning a new actor, including:
    /// - Creating communication channels
    /// - Spawning the actor runtime in a new task
    /// - Registering the actor with the runtime
    ///
    /// If no manifest is provided, the actor uses global handler defaults.
    /// Set up an actor (and optionally fire its init).
    ///
    /// `response_tx` is fired by this function or the detached init task
    /// it spawns — never by the caller. This is what unblocks the runtime
    /// command loop: when `call_init = true`, the init RPC runs in a
    /// detached tokio task so the runtime can return to processing other
    /// commands (notably another `SpawnActor` issued from inside the
    /// just-spawned actor's `init`, via `supervisor.spawn`).
    #[allow(clippy::too_many_arguments)]
    async fn spawn_actor(
        &mut self,
        wasm_bytes: Vec<u8>,
        name: Option<String>,
        manifest: Option<ManifestConfig>,
        init_state: Value,
        call_init: bool,
        subscription_tx: Option<Sender<(TheaterId, ChainEvent)>>,
        parent_id: Option<TheaterId>,
        response_tx: oneshot::Sender<std::result::Result<TheaterId, SpawnError>>,
    ) {
        let actor_name = name.unwrap_or_else(|| "<unnamed>".to_string());
        debug!("Starting actor spawn process for: {}", actor_name);
        debug!("WASM bytes: {} bytes", wasm_bytes.len());

        // Create a shutdown controller for this specific actor
        let mut shutdown_controller = ShutdownController::new();
        let (mailbox_tx, _mailbox_rx) = mpsc::channel(100);
        let (operation_tx, operation_rx) = mpsc::channel(100);
        let (info_tx, info_rx) = mpsc::channel(100);
        let (control_tx, control_rx) = mpsc::channel(100);
        let theater_tx = self.theater_tx.clone();

        let shutdown_receiver = shutdown_controller.subscribe();
        let actor_operation_tx = operation_tx.clone();
        let actor_info_tx = info_tx.clone();
        let actor_control_tx = control_tx.clone();
        let _shutdown_receiver_clone = shutdown_receiver;
        let _actor_sender = mailbox_tx.clone();

        let actor_id = TheaterId::generate();
        debug!("Initializing actor runtime");
        debug!("Starting actor runtime");

        let chain = Arc::new(RwLock::new(StateChain::new(actor_id)));

        // Register the optional subscription_tx + all global subscribers
        // BEFORE inserting the chain so no event escapes between actor
        // init and subscription.
        {
            let mut chain_guard = chain.write().await;
            if let Some(tx) = subscription_tx {
                chain_guard.add_subscriber(tx);
            }
            for global in self.global_subscribers.iter().cloned() {
                chain_guard.add_subscriber(global);
            }
        }

        self.chains.insert(actor_id, chain.clone());

        // The caller resolved `init_state` ahead of time (manifest precedence,
        // defaults, etc. live in the caller). The runtime no longer stores it:
        // state lives inside the module, so `init_state` is delivered to the
        // actor as the *argument* of its `init` export below (see the init-fire).
        let built = match parent_id {
            // Started by the host: root is the parent and the host's handlers
            // are the templates.
            None => match manifest {
                Some(ref manifest) => {
                    self.create_handler_registry_for_manifest(
                        manifest,
                        &HandlerPermission::root(),
                        &self.handler_registry,
                        None,
                    )
                    .await
                }
                None => {
                    let permissions = HandlerPermission::calculate_effective(
                        &HandlerPermission::root(),
                        &HandlerPermissionPolicy::default(),
                    );
                    // Its handlers hold the grant it is recorded with.
                    let registry = self
                        .handler_registry
                        .clone_with_configs(&[], Some(&permissions));
                    Ok(ActorHandlers {
                        child_handlers: registry.clone(),
                        registry,
                        permissions,
                    })
                }
            },
            // Spawned by an actor: start from what the spawner has. If the
            // spawner is gone there is nothing to narrow from, so refuse
            // rather than fall back to root.
            Some(parent) => match self.actors.get(&parent) {
                Some(spawner) => {
                    let manifest = manifest.clone().unwrap_or_else(|| ManifestConfig {
                        name: actor_name.clone(),
                        version: String::new(),
                        package: String::new(),
                        description: None,
                        long_description: None,
                        initial_state: None,
                        static_package: false,
                        permission_policy: HandlerPermissionPolicy::default(),
                        handlers: Vec::new(),
                    });
                    self.create_handler_registry_for_manifest(
                        &manifest,
                        &spawner.permissions,
                        &spawner.child_handlers,
                        Some(parent),
                    )
                    .await
                }
                None => Err(anyhow::anyhow!(
                    "spawner {} is not running; cannot compute the child's permissions",
                    parent
                )),
            },
        };
        let ActorHandlers {
            registry: mut handler_registry,
            child_handlers,
            permissions,
        } = match built {
            Ok(b) => b,
            Err(e) => {
                error!("Failed to build handler registry: {}", e);
                let _ = response_tx.send(Err(SpawnError::HandlerRegistry(format!("{}", e))));
                return;
            }
        };
        handler_registry.set_parent_id(parent_id);
        let handler_names = handler_registry.names();

        // Start the actor in a detached task. The pack runtime (and the
        // wasmtime Engine inside it) is shared across every spawn —
        // `Arc::clone` is cheap and lets a future compile cache hit
        // across spawns.
        let actor_id_for_task = actor_id;
        let actor_name_for_task = actor_name.clone();
        let pack_runtime = self.pack_runtime.clone();

        // Create channel to receive setup result
        let (setup_tx, setup_rx) =
            tokio::sync::oneshot::channel::<Result<MetadataWithHashes, ActorRuntimeError>>();

        let executor_for_actor = self.executor.clone();
        let usage = Arc::new(crate::actor::usage::UsageCounters::default());
        let usage_for_actor = usage.clone();
        let actor_runtime_process = self.executor.spawn(Box::pin(async move {
            let _actor_runtime = ActorRuntime::start(
                actor_id_for_task,
                actor_name_for_task,
                wasm_bytes,
                pack_runtime,
                chain,
                handler_registry,
                theater_tx,
                operation_rx,
                actor_operation_tx,
                info_rx,
                actor_info_tx,
                control_rx,
                actor_control_tx,
                executor_for_actor,
                usage_for_actor,
                Some(setup_tx),
            )
            .await;
        }));

        // Wait for setup to complete
        // On success the actor hands back its decoded metadata; cache it on the
        // process so rpc.describe can read it without the execution lock.
        let actor_metadata = match setup_rx.await {
            Ok(Ok(metadata)) => {
                debug!("Actor {} setup completed successfully", actor_id);
                std::sync::Arc::new(metadata)
            }
            Ok(Err(e)) => {
                error!("Actor {} setup failed: {}", actor_id, e);
                // The structured setup error rides response_tx directly now.
                let _ = response_tx.send(Err(SpawnError::Setup(e)));
                return;
            }
            Err(_) => {
                error!("Actor {} setup channel closed unexpectedly", actor_id);
                let _ = response_tx.send(Err(SpawnError::SetupChannelClosed));
                return;
            }
        };

        // Create ActorHandle for lifecycle notification before moving channels.
        // Also used to fire actor.init below when `call_init` is true.
        let actor_handle = crate::actor::handle::ActorHandle::new(
            operation_tx.clone(),
            info_tx.clone(),
            control_tx.clone(),
        );

        let process = ActorProcess {
            actor_id,
            name: actor_name,
            process: actor_runtime_process,
            mailbox_tx,
            operation_tx,
            info_tx,
            control_tx,
            status: ActorStatus::Running,
            manifest,
            shutdown_controller,
            metadata: actor_metadata,
            permissions,
            handlers: handler_names,
            child_handlers,
            usage,
            memory: None,
        };

        self.register_actor(process);
        debug!("Actor process registered with runtime");

        // Notify runtime-wide spawn subscribers (births only); reap closed ones.
        if !self.spawn_subscribers.is_empty() {
            let name = self
                .actors
                .get(&actor_id)
                .map(|p| p.name.clone())
                .unwrap_or_default();
            let note = (actor_id, name, parent_id);
            self.spawn_subscribers.retain(|s| {
                !matches!(
                    s.try_send(note.clone()),
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_))
                )
            });
        }
        // Setup is complete; the actor is reachable by RPC. From here on we
        // must not hold the runtime command loop. For `call_init = false`,
        // fire response_tx immediately and return. For `call_init = true`,
        // detach the init RPC into a tokio task and let response_tx fire
        // there — that's what lets supervisor.spawn-from-inside-init work
        // (the new SpawnActor command for the child can be picked up by the
        // command loop while the parent's init is still mid-flight).
        if call_init {
            let init_phase_start = Instant::now();
            // Fire-and-forget: the init task detaches (dropping the handle does not
            // cancel it on the native driver), so response_tx fires from inside it.
            let _init_task = self.executor.spawn(Box::pin(async move {
                // Deliver the resolved init config (manifest initial_state) as the
                // argument to the actor's `init` export — the actor builds its
                // in-module state from it. Nothing is threaded back.
                let init_params = init_state;
                let init_fut = actor_handle
                    .call_function("theater:simple/actor.init".to_string(), init_params);
                tokio::pin!(init_fut);

                // Watchdog: warn loudly and periodically while init has not
                // returned, so a runaway/thrashing entry decode (which wasmtime
                // can't interrupt here — no fuel/epoch) surfaces as a legible
                // signal instead of an actor that silently never becomes ready.
                // A normal fast init completes on the first select and never
                // trips the timer.
                let mut watchdog = tokio::time::interval(INIT_WATCHDOG_WARN_INTERVAL);
                watchdog.tick().await; // first tick is immediate; discard it
                let result = loop {
                    tokio::select! {
                        r = &mut init_fut => break r,
                        _ = watchdog.tick() => {
                            warn!(
                                phase = "runtime.init",
                                actor_id = %actor_id,
                                elapsed_ms = init_phase_start.elapsed().as_millis() as u64,
                                "actor.init has not returned after {}s and the actor is not yet \
                                 serving — the guest may be spinning or thrashing in its entry/init \
                                 (e.g. a runaway composite_abi decode or bundled-allocator growth); \
                                 check for a runaway init",
                                init_phase_start.elapsed().as_secs(),
                            );
                        }
                    }
                };

                match result {
                    Ok(_) => {
                        debug!("Actor {} init completed", actor_id);
                        let _ = response_tx.send(Ok(actor_id));
                    }
                    Err(e) => {
                        error!("Actor {} init failed: {}", actor_id, e);
                        let _ = response_tx.send(Err(SpawnError::Init(e)));
                    }
                }
            }));
        } else {
            let _ = response_tx.send(Ok(actor_id));
        }
    }

    async fn handle_actor_error(&mut self, actor_id: TheaterId, error: ActorError) -> Result<()> {
        debug!("Handling error event for actor: {:?}", actor_id);

        // The actor crashed — tear it down forcefully (its wasm is broken; do
        // NOT run its graceful shutdown handlers / wait on a corpse) and record
        // the terminal event as `Failed{error}`.
        debug!("Shutting down actor {:?} due to error", actor_id);
        self.stop_actor(actor_id, ShutdownType::Panicked(error.to_string()))
            .await
            .map_err(|e| {
                error!("Failed to stop actor after error: {}", e);
                e
            })?;

        Ok(())
    }

    /// Initiate an actor's teardown at the stop-*decision*: record the cause,
    /// **emit the one terminal lifecycle event**, and signal the actor task —
    /// then return (fire-and-forget).
    ///
    /// Emitting the terminal here (rather than on the actor's self-report) means
    /// the death is recorded — and monitors + the fate cascade fire — even if
    /// the actor wedges and never completes. The actor task then tears *itself*
    /// down (bounded; handlers + resources included) and self-reports
    /// [`TheaterCommand::ActorShutdownComplete`], where the runtime does the
    /// mechanical finalization (deregister / channel cleanup). The runtime never
    /// waits on the shutdown here, so a big subtree never blocks the loop.
    ///
    /// Idempotent: a second call while already `Stopping` is a no-op (the
    /// `status` is the guard), so an actor reached by two death paths at once
    /// emits exactly one terminal.
    ///
    /// Returns the teardown-completion ack receiver (the actor control loop
    /// sends on it AFTER its bounded teardown — handlers signalled + loops
    /// exited). Callers that need teardown to be DONE before proceeding (e.g.
    /// the external stop that precedes a rebind) await it; fire-and-forget
    /// callers (drain, fate cascade) drop it. `None` when there was nothing to
    /// signal (unknown / already-stopping actor, or the control channel is
    /// gone), so there is no ack to wait for.
    async fn initiate_teardown(
        &mut self,
        actor_id: TheaterId,
        cause: crate::events::lifecycle::TerminationCause,
        force: bool,
    ) -> Option<oneshot::Receiver<Result<(), ActorError>>> {
        // Guard + record the cause + take the control channel (scoped so the
        // `&mut self.actors` borrow ends before we touch `self.chains`).
        let (control_tx, name, memory) = {
            let proc = match self.actors.get_mut(&actor_id) {
                Some(p) => p,
                None => return None,
            };
            if matches!(proc.status, ActorStatus::Stopping(_)) {
                return None; // already stopping
            }
            proc.status = ActorStatus::Stopping(cause.clone());
            (
                proc.control_tx.clone(),
                proc.name.clone(),
                proc.memory.take(),
            )
        };

        // Emit the terminal event to the actor's chain (still present until
        // ActorShutdownComplete). This is what monitors + the cascade key on.
        if let Some(chain) = self.chains.get(&actor_id) {
            let mut chain = chain.write().await;
            let _ = chain
                .add_typed_event(crate::events::ChainEventData {
                    event_type: "terminated".to_string(),
                    data: crate::events::ChainEventPayload::Lifecycle(
                        crate::events::lifecycle::ActorLifecycleEvent::Terminated {
                            cause: cause.clone(),
                        },
                    ),
                })
                .await;
            if matches!(
                cause,
                crate::events::lifecycle::TerminationCause::Panicked { .. }
            ) {
                self.post_mortems.keep(PostMortem {
                    actor_id,
                    name,
                    cause,
                    events: chain.recent(),
                    memory,
                });
            }
        }

        // Signal the actor task. `Terminate` for a force-kill (abort loops),
        // `Shutdown` for the graceful path; either way the task runs its own
        // bounded teardown and self-reports. The ack is returned to the caller
        // (sent by the control loop AFTER teardown) — see the doc comment.
        let (ack_tx, ack_rx) = oneshot::channel();
        let ctrl = if force {
            ActorControl::Terminate {
                response_tx: ack_tx,
            }
        } else {
            ActorControl::Shutdown {
                response_tx: ack_tx,
            }
        };
        if let Err(e) = control_tx.try_send(ctrl) {
            warn!("Failed to signal teardown for {:?}: {}", actor_id, e);
            return None; // never delivered → no ack will come
        }
        Some(ack_rx)
    }

    /// Stop an actor by [`ShutdownType`] — a thin wrapper over
    /// [`Self::initiate_teardown`] mapping the shutdown kind to the recorded
    /// terminal cause (`Graceful`→`Stopped`, `Force`→`Killed`,
    /// `Panicked`→`Panicked`). The real teardown is the actor task's job (see
    /// `initiate_teardown`); this only signals it and, optionally, waits.
    /// `await_teardown`: when true (the external-stop path), block until the
    /// actor's teardown actually completes before returning, so a caller that
    /// immediately rebinds does not race the old actor's resource release. When
    /// false (internal sweeps / error path), stay fire-and-forget.
    /// Fire-and-forget: signal the actor's teardown and return as soon as it is
    /// QUEUED (the real teardown is the actor task's job — see
    /// `initiate_teardown`). This NEVER blocks the caller on the teardown ack.
    ///
    /// The external-stop path that must wait for the actor's resources (its
    /// listener fd) to be released before a rebind — the #225/#618 guarantee —
    /// does NOT use this; it calls `initiate_teardown` directly and awaits the
    /// returned ack OFF the central command loop (see the `StopActor` arm), so
    /// one stop can never serialize every other actor's commands behind it.
    async fn stop_actor(&mut self, actor_id: TheaterId, shutdown_type: ShutdownType) -> Result<()> {
        use crate::events::lifecycle::TerminationCause;
        let (cause, force) = match shutdown_type {
            ShutdownType::Graceful => (TerminationCause::Stopped, false),
            ShutdownType::Force => (TerminationCause::Killed, true),
            ShutdownType::Panicked(e) => (TerminationCause::Panicked { error: e }, false),
        };
        let _ = self.initiate_teardown(actor_id, cause, force).await;
        Ok(())
    }

    async fn get_actor_state(&self, actor_id: TheaterId) -> Result<Value> {
        if let Some(proc) = self.actors.get(&actor_id) {
            // Send a message to get the actor's state
            let (tx, rx) = oneshot::channel();
            proc.info_tx
                .send(ActorInfo::GetState { response_tx: tx })
                .await?;

            match rx.await {
                Ok(state) => Ok(state?),
                Err(e) => Err(anyhow::anyhow!("Failed to receive state: {}", e)),
            }
        } else {
            // The error here needs to be anyhow::Error since that's what the function returns
            Err(anyhow::Error::new(TheaterRuntimeError::ActorNotFound(
                actor_id,
            )))
        }
    }

    // Get status of a specific channel
    pub async fn get_channel_status(
        &self,
        channel_id: &ChannelId,
    ) -> Option<Vec<ChannelParticipant>> {
        self.channels
            .get(channel_id)
            .map(|participants| participants.iter().cloned().collect())
    }

    // Get a list of all channels and their participants
    pub async fn list_channels(&self) -> Vec<(ChannelId, Vec<ChannelParticipant>)> {
        self.channels
            .iter()
            .map(|(id, participants)| (id.clone(), participants.iter().cloned().collect()))
            .collect()
    }

    /// Creates a handler registry for a specific actor based on its manifest.
    ///
    /// This method applies per-actor handler configurations from the manifest.
    /// Each handler in the registry will receive its matching config (if any)
    /// when `create_instance` is called.
    ///
    /// Special handling for replay: If the manifest contains a replay handler
    /// configuration, this method will load the chain and prepend a ReplayHandler.
    ///
    /// `parent_permissions` and `templates` are the spawner's effective set and
    /// handlers (root and the host's handlers for an actor the host started).
    /// The actor's set is the parent's narrowed by its manifest policy. When
    /// `spawner` is set, its `[[handler]]` configs must not exceed that set nor
    /// the spawner's own handler configs, or the spawn is refused.
    async fn create_handler_registry_for_manifest(
        &self,
        manifest: &ManifestConfig,
        parent_permissions: &HandlerPermission,
        templates: &HandlerRegistry,
        spawner: Option<TheaterId>,
    ) -> Result<ActorHandlers> {
        // Control caps (runtime) default-deny, so an actor gets them only by
        // declaring an explicit restrict grant, and never beyond its parent's.
        manifest
            .permission_policy
            .check_enforced()
            .map_err(|e| anyhow::anyhow!("manifest {}: {}", manifest.name, e))?;
        let effective = manifest.calculate_effective_permissions(parent_permissions);
        self.handler_registry
            .check_deny_blocks(&manifest.handlers)
            .map_err(|e| anyhow::anyhow!("invalid manifest: {}", e))?;
        let mut registry = match spawner {
            None => templates.clone_with_configs(&manifest.handlers, Some(&effective)),
            Some(spawner) => {
                crate::config::enforcement::validate_manifest_permissions(manifest, &effective)
                    .map_err(|e| {
                        anyhow::anyhow!("manifest exceeds what spawner {} has: {}", spawner, e)
                    })?;
                // The replay chain is read from the host below, so it must be
                // one of the spawner's files, not any host path.
                for config in manifest
                    .handlers
                    .iter()
                    .filter(|c| c.type_name() == "replay")
                {
                    let replay: crate::config::actor_manifest::ReplayHandlerConfig =
                        config.parse().map_err(|e| {
                            anyhow::anyhow!("[[handler]] 'replay': invalid config: {}", e)
                        })?;
                    templates
                        .check_child_path("filesystem", "chain", &replay.chain)
                        .map_err(|e| {
                            anyhow::anyhow!(
                                "manifest exceeds what spawner {} has: [[handler]] 'replay': {}",
                                spawner,
                                e
                            )
                        })?;
                }
                templates
                    .narrow_with_configs(&manifest.handlers, Some(&effective))
                    .map_err(|e| {
                        anyhow::anyhow!("manifest exceeds what spawner {} has: {}", spawner, e)
                    })?
            }
        };
        // Copies for this actor's own children, taken before any replay
        // handler is prepended.
        let child_handlers = registry.clone();

        // Special handling for replay handler - needs to load chain file
        for handler_config in &manifest.handlers {
            if handler_config.type_name() == "replay" {
                let config: crate::config::actor_manifest::ReplayHandlerConfig =
                    handler_config.parse().map_err(|e| {
                        TheaterRuntimeError::ActorInitializationError(format!(
                            "Invalid replay handler config: {}",
                            e
                        ))
                    })?;
                info!(
                    "Found replay handler config, loading chain from: {:?}",
                    config.chain
                );

                // Load the chain from a JSON array file. The producer (a
                // subscriber actor or external tool) is responsible for
                // writing this file — the runtime no longer emits one.
                let chain_bytes = std::fs::read(&config.chain).map_err(|e| {
                    TheaterRuntimeError::ActorInitializationError(format!(
                        "Failed to read replay chain file {:?}: {}",
                        config.chain, e
                    ))
                })?;
                let chain_events: Vec<ChainEvent> =
                    serde_json::from_slice(&chain_bytes).map_err(|e| {
                        TheaterRuntimeError::ActorInitializationError(format!(
                            "Failed to parse replay chain file {:?}: {}",
                            config.chain, e
                        ))
                    })?;

                info!(
                    "Loaded replay chain with {} events from {:?}",
                    chain_events.len(),
                    config.chain
                );

                // Store the replay chain in the registry for handlers that need it
                registry.set_replay_chain(chain_events.clone());

                // Prepend ReplayHandler to intercept imports
                registry.prepend(ReplayHandler::new(chain_events));
                break;
            }
        }

        Ok(ActorHandlers {
            registry,
            child_handlers,
            permissions: effective,
        })
    }

    /// Stops the entire runtime and all actors gracefully.
    ///
    /// ## Returns
    ///
    /// * `Ok(())` - The runtime was successfully stopped
    /// * `Err(anyhow::Error)` - An error occurred during the stop process
    ///
    /// ## Example
    ///
    /// ```rust,no_run
    /// # use theater::theater_runtime::TheaterRuntime;
    /// # use anyhow::Result;
    /// #
    /// # async fn example(mut runtime: TheaterRuntime<theater_native::TokioSpawn>) -> Result<()> {
    /// // Shut down the runtime
    /// runtime.stop().await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// ## Implementation Notes
    ///
    /// This method stops all actors managed by the runtime and cleans up any resources.
    pub async fn stop(&mut self) -> Result<()> {
        info!("Initiating theater runtime shutdown");

        // Stop all actors
        for actor_id in self.actors.keys().cloned().collect::<Vec<_>>() {
            debug!("Stopping actor {} as part of theater shutdown", actor_id);
            if let Err(e) = self.stop_actor(actor_id, ShutdownType::Graceful).await {
                error!("Error stopping actor during shutdown: {}", e);
                // Continue with other actors even if one fails
            }
        }

        // Clear any remaining channel registrations
        if !self.channels.is_empty() {
            debug!(
                "Clearing {} remaining channel registrations",
                self.channels.len()
            );
            self.channels.clear();
        }

        info!("Theater runtime shutdown complete");
        Ok(())
    }
}
