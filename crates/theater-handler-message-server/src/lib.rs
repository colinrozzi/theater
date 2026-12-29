//! Theater Message Server Handler
//!
//! Provides actor-to-actor messaging capabilities including:
//! - One-way send messages
//! - Request-response patterns
//! - Bidirectional channels
//!
//! # TODO: Messaging Address Refactor
//!
//! Currently this handler uses `TheaterId` (the runtime's internal actor identifier)
//! for message addressing. This is problematic because:
//!
//! 1. TheaterId is a runtime concept - it's generated when spawning actors and is
//!    non-deterministic (uses UUIDs)
//! 2. Using TheaterId for messaging couples the actor's identity to runtime internals
//! 3. This breaks chain reproducibility - the same actor run twice gets different IDs,
//!    so message addresses in the chain differ
//!
//! The messaging system should have its own address concept that is:
//! - Separate from the runtime's internal actor tracking
//! - Configurable/deterministic (e.g., from manifest config)
//! - Part of the actor's "world" rather than runtime internals
//!
//! This would allow:
//! - Actors to have stable, reproducible addresses
//! - Chain events to be deterministic
//! - Clear separation between runtime bookkeeping and actor behavior

pub mod events;

use theater::actor::handle::ActorHandle;
use theater::actor::types::ActorError;
use theater::actor::waits::Waits;
use theater::config::permissions::{HandlerPermission, MessageServerPermissions};
use theater::handler::{Handler, HandlerContext, SharedActorInstance};
use theater::messages::{
    ActorChannelClose, ActorChannelInitiated, ActorChannelMessage, ActorChannelOpen, ActorMessage,
    ActorRequest, ActorSend, ChannelId, ChannelParticipant, MessageCommand,
};
use theater::shutdown::ShutdownReceiver;
use theater::TheaterId;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Configuration for the message-server handler.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct MessageServerConfig {
    /// Which actors may `send`, `request` or `open-channel` to this one:
    /// `"any"`, `"spawner"`, `"children"` (actors it spawned) or an actor id;
    /// `[]` = no actor, only the host. Its spawner may always. Messages the
    /// host routes directly, and messages on a channel already open, are not
    /// checked. Unset in a manifest block keeps the rule the actor would get
    /// without the block (the host's, or its spawner's); a handler with no
    /// rule anywhere takes messages from any actor. The same rule as rpc's
    /// `callers`.
    #[serde(default)]
    pub senders: Option<Vec<String>>,
}

impl MessageServerConfig {
    /// A child's config may only narrow this (the spawner's): each sender
    /// it names must be in the spawner's list, or be its spawner. Names are
    /// compared as written. Unset keeps the spawner's rule, so it always passes.
    fn check_child(&self, child: &Self) -> Result<(), String> {
        let Some(ref allowed) = self.senders else {
            return Ok(());
        };
        if allowed.iter().any(|s| s == "any") {
            return Ok(());
        }
        match child.senders {
            None => Ok(()),
            Some(ref asked) => match asked
                .iter()
                .find(|s| *s != "spawner" && !allowed.contains(s))
            {
                Some(s) => Err(format!(
                    "senders entry {s:?} is not in the spawner's {allowed:?}"
                )),
                None => Ok(()),
            },
        }
    }
}

/// An actor as a message recipient: who spawned it and who may message it.
#[derive(Debug, Clone)]
struct Recipient {
    parent: Option<TheaterId>,
    senders: Option<Vec<String>>,
}

/// Every actor with this handler, shared by all its instances in a runtime,
/// so a send can check the target's rule. Written when an actor's host
/// functions are registered, dropped at its shutdown.
type Recipients = Arc<Mutex<HashMap<TheaterId, Recipient>>>;

/// `sender` may message `target`. A target with no entry (it never
/// registered this handler) takes messages from any actor, like one with no
/// `senders`.
fn check_send(recipients: &Recipients, sender: TheaterId, target: TheaterId) -> Result<(), String> {
    let recipients = recipients.lock().unwrap();
    let Some(recipient) = recipients.get(&target) else {
        return Ok(());
    };
    let Some(ref senders) = recipient.senders else {
        return Ok(());
    };
    if recipient.parent == Some(sender) {
        return Ok(());
    }
    let sender_parent = recipients.get(&sender).and_then(|r| r.parent);
    let admitted = senders.iter().any(|s| match s.as_str() {
        "any" => true,
        "spawner" => false, // the spawner was admitted above
        "children" => sender_parent == Some(target),
        id => id.parse::<TheaterId>().ok() == Some(sender),
    });
    if admitted {
        return Ok(());
    }
    let who = if senders.is_empty() {
        "no actor (only the host)".to_string()
    } else {
        senders.join(", ")
    };
    Err(format!(
        "message refused: {target} accepts messages from: {who} (not {sender})"
    ))
}
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Instant;
use thiserror::Error;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::{OwnedPermit, Receiver, Sender, WeakSender};
use tokio::sync::{oneshot, Notify};
use tracing::{debug, error, info};

/// Drops at scope exit and emits a `phase=... elapsed_ms=...` debug line.
/// One line per host fn invocation, on every return path including `?`
/// short-circuits.
struct PhaseLog {
    name: &'static str,
    start: Instant,
}

impl PhaseLog {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            start: Instant::now(),
        }
    }
}

impl Drop for PhaseLog {
    fn drop(&mut self) {
        debug!(
            phase = self.name,
            elapsed_ms = self.start.elapsed().as_millis() as u64,
            "message_server phase complete",
        );
    }
}
use uuid::Uuid;

// Pack integration
use theater::pack_bridge::{
    pact_result_host_fn, parse_pact, plain_host_fn, InterfaceImpl, TypeHash, Value, ValueType,
};

/// Errors that can occur during message server operations
#[derive(Error, Debug)]
pub enum MessageServerError {
    #[error("Handler error: {0}")]
    HandlerError(String),

    #[error("Actor error: {0}")]
    ActorError(#[from] ActorError),

    #[error("Serialization error: {0}")]
    SerializationError(#[from] serde_json::Error),
}

// ============================================================================
// Interface Declarations
// ============================================================================

/// Embedded message-server.pact file content
const MESSAGE_SERVER_PACT: &str = include_str!("../message-server.pact");

/// Declare the theater:simple/message-server-host interface from the pact file.
///
/// Functions for actor-to-actor messaging:
/// - register() -> result<_, string>  // Register with router and start message consumption
/// - send(address: string, msg: list<u8>) -> result<_, string>
/// - request(address: string, msg: list<u8>) -> result<list<u8>, string>
/// - list-outstanding-requests() -> list<string>
/// - respond-to-request(request-id: string, response: list<u8>) -> result<_, string>
/// - cancel-request(request-id: string) -> result<_, string>
/// - open-channel(address: string, initial-msg: list<u8>) -> result<string, string>
/// - send-on-channel(channel-id: string, msg: list<u8>) -> result<_, string>
/// - close-channel(channel-id: string) -> result<_, string>
fn message_server_interface() -> InterfaceImpl {
    let pact =
        parse_pact(MESSAGE_SERVER_PACT).expect("embedded message-server.pact should be valid");
    InterfaceImpl::from_pact(&pact)
}

/// Channel acceptance response
#[derive(Debug, Deserialize, Serialize)]
pub struct ChannelAccept {
    pub accepted: bool,
    pub message: Option<Vec<u8>>,
}

/// State for a single channel
#[derive(Clone, Debug)]
struct ChannelState {
    initiator_id: ChannelParticipant,
    target_id: ChannelParticipant,
    is_open: bool,
}

/// Commands sent to the MessageRouter task
enum RouterCommand {
    RegisterActor {
        actor_id: TheaterId,
        mailbox_tx: Sender<ActorMessage>,
        response_tx: tokio::sync::oneshot::Sender<()>,
    },
    UnregisterActor {
        actor_id: TheaterId,
    },
    RouteMessage {
        command: MessageCommand,
        sender: Option<Sending>,
    },
    /// The target of a channel open didn't accept it
    ForgetChannel {
        channel_id: ChannelId,
    },
}

/// The actor whose call sends a message, and waits while the target's mailbox
/// is full. `None` in its place: the host, which no actor waits on, or an actor
/// whose call has already begun a wait on the target.
struct Sending {
    actor_id: TheaterId,
    waits: Waits,
}

/// High-throughput message router using channel-based architecture (no locks!)
///
/// This router runs as a single task that owns the actor registry HashMap.
/// All operations go through message passing, eliminating lock contention.
/// Can handle 100k+ messages/sec with zero blocking: a message that has to wait,
/// for room in a mailbox or for an answer, waits in a task of its own.
#[derive(Clone)]
pub struct MessageRouter {
    command_tx: Sender<RouterCommand>,
}

impl Default for MessageRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl MessageRouter {
    /// Create a new MessageRouter and spawn its background task
    pub fn new() -> Self {
        let (command_tx, command_rx) = tokio::sync::mpsc::channel(10000);

        // Spawn the router task that owns the actor registry
        tokio::spawn(Self::router_task(command_tx.downgrade(), command_rx));

        Self { command_tx }
    }

    /// Register an actor with the router
    pub async fn register_actor(
        &self,
        actor_id: TheaterId,
        mailbox_tx: Sender<ActorMessage>,
    ) -> Result<()> {
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();

        self.command_tx
            .send(RouterCommand::RegisterActor {
                actor_id,
                mailbox_tx,
                response_tx,
            })
            .await
            .map_err(|e| anyhow::anyhow!("Failed to send register command: {}", e))?;

        response_rx
            .await
            .map_err(|e| anyhow::anyhow!("Failed to receive registration confirmation: {}", e))?;

        Ok(())
    }

    /// Unregister an actor from the router
    pub async fn unregister_actor(&self, actor_id: TheaterId) {
        let _ = self
            .command_tx
            .send(RouterCommand::UnregisterActor { actor_id })
            .await;
    }

    /// Route a message command to the appropriate actor
    pub async fn route_message(&self, command: MessageCommand) -> Result<()> {
        self.route(command, None).await
    }

    async fn route(&self, command: MessageCommand, sender: Option<Sending>) -> Result<()> {
        self.command_tx
            .send(RouterCommand::RouteMessage { command, sender })
            .await
            .map_err(|e| anyhow::anyhow!("Failed to send route command: {}", e))?;

        Ok(())
    }

    /// Main router task - owns the actor registry, zero lock contention!
    async fn router_task(
        command_tx: WeakSender<RouterCommand>,
        mut command_rx: Receiver<RouterCommand>,
    ) {
        info!("MessageRouter task started");

        // These HashMaps are owned by this task - no Arc, no RwLock needed!
        let mut actors: HashMap<TheaterId, Sender<ActorMessage>> = HashMap::new();
        let mut channels: HashMap<ChannelId, ChannelState> = HashMap::new();

        while let Some(cmd) = command_rx.recv().await {
            match cmd {
                RouterCommand::RegisterActor {
                    actor_id,
                    mailbox_tx,
                    response_tx,
                } => {
                    info!("Router: Registering actor {}", actor_id);
                    actors.insert(actor_id, mailbox_tx);
                    let _ = response_tx.send(());
                }

                RouterCommand::UnregisterActor { actor_id } => {
                    info!("Router: Unregistering actor {}", actor_id);
                    actors.remove(&actor_id);
                }

                RouterCommand::RouteMessage { command, sender } => {
                    Self::handle_route_command(&command_tx, &actors, &mut channels, command, sender)
                        .await
                }

                RouterCommand::ForgetChannel { channel_id } => {
                    channels.remove(&channel_id);
                }
            }
        }

        info!("MessageRouter task stopped");
    }

    /// Put `message` in `target_id`'s mailbox, and answer once it is there. If the
    /// mailbox is full, that is when it has room; or it is an error now, if the
    /// target is waiting on the sender and so will never make any.
    async fn deliver(
        mailbox: &Sender<ActorMessage>,
        target_id: TheaterId,
        message: ActorMessage,
        sender: Option<Sending>,
        response_tx: oneshot::Sender<Result<()>>,
    ) {
        let message = match mailbox.try_send(message) {
            Ok(()) => {
                let _ = response_tx.send(Ok(()));
                return;
            }
            Err(TrySendError::Closed(_)) => {
                let _ = response_tx.send(Err(anyhow::anyhow!("Actor stopped: {}", target_id)));
                return;
            }
            Err(TrySendError::Full(message)) => message,
        };
        let put = move |room: Result<OwnedPermit<_>, _>| match room {
            Ok(room) => {
                room.send(message);
                Ok(())
            }
            Err(_) => Err(anyhow::anyhow!("Actor stopped: {}", target_id)),
        };

        // Take a place in the mailbox's queue here, not in the task, so messages
        // that have to wait still arrive in the order they were routed.
        // (Unconstrained: the first poll must not be put off by tokio's budget.)
        let mut room = Box::pin(tokio::task::unconstrained(mailbox.clone().reserve_owned()));
        if let Poll::Ready(room) = poll_fn(|cx| Poll::Ready(room.as_mut().poll(cx))).await {
            let _ = response_tx.send(put(room));
            return;
        }
        tokio::spawn(async move {
            let mut waiting = None;
            if let Some(Sending { actor_id, waits }) = sender {
                tokio::select! {
                    biased;
                    room = &mut room => {
                        let _ = response_tx.send(put(room));
                        return;
                    }
                    begun = waits.begin(actor_id, target_id) => match begun {
                        Ok(begun) => waiting = Some(begun),
                        Err(deadlock) => {
                            let _ = response_tx.send(Err(anyhow::anyhow!(
                                "mailbox full: {}: {}",
                                target_id,
                                deadlock
                            )));
                            return;
                        }
                    },
                }
            }
            let sent = put(room.await);
            // Before the sender hears, as it may go on to wait on another actor.
            drop(waiting);
            let _ = response_tx.send(sent);
        });
    }

    /// Handle routing a MessageCommand to the appropriate actor
    async fn handle_route_command(
        command_tx: &WeakSender<RouterCommand>,
        actors: &HashMap<TheaterId, Sender<ActorMessage>>,
        channels: &mut HashMap<ChannelId, ChannelState>,
        command: MessageCommand,
        sender: Option<Sending>,
    ) {
        match command {
            MessageCommand::SendMessage {
                target_id,
                message,
                response_tx,
            } => {
                if let Some(mailbox) = actors.get(&target_id) {
                    Self::deliver(mailbox, target_id, message, sender, response_tx).await;
                } else {
                    let _ =
                        response_tx.send(Err(anyhow::anyhow!("Actor not found: {}", target_id)));
                }
            }

            MessageCommand::OpenChannel {
                target_id,
                channel_id,
                initiator_id,
                initial_message,
                response_tx,
            } => {
                // Extract actor ID from ChannelParticipant
                let actor_id = match &target_id {
                    ChannelParticipant::Actor(id) => id,
                    ChannelParticipant::External => {
                        let _ = response_tx.send(Err(anyhow::anyhow!(
                            "Cannot open channel to external participant"
                        )));
                        return;
                    }
                };

                if let Some(mailbox) = actors.get(actor_id) {
                    // Create a wrapper response channel to track the channel opening
                    let (wrapped_response_tx, wrapped_response_rx) =
                        tokio::sync::oneshot::channel();

                    let msg = ActorMessage::ChannelOpen(ActorChannelOpen {
                        channel_id: channel_id.clone(),
                        initiator_id: initiator_id.clone(),
                        response_tx: wrapped_response_tx,
                        initial_msg: initial_message,
                    });

                    // Track the channel first, so the target can use it as soon as it
                    // has the open.
                    info!(
                        "Router: Tracking channel {} (initiator: {:?}, target: {:?})",
                        channel_id, initiator_id, target_id
                    );
                    channels.insert(
                        channel_id.clone(),
                        ChannelState {
                            initiator_id,
                            target_id: target_id.clone(),
                            is_open: true,
                        },
                    );
                    let (delivered_tx, delivered_rx) = tokio::sync::oneshot::channel();
                    Self::deliver(mailbox, *actor_id, msg, sender, delivered_tx).await;

                    // The answer takes as long as the target does, so it is waited
                    // for here and not by the router.
                    let command_tx = command_tx.clone();
                    tokio::spawn(async move {
                        let answer = match delivered_rx.await {
                            Ok(Ok(())) => wrapped_response_rx.await.unwrap_or_else(|e| {
                                Err(anyhow::anyhow!(
                                    "Actor didn't respond to channel open: {}",
                                    e
                                ))
                            }),
                            Ok(Err(e)) => Err(e),
                            Err(e) => Err(anyhow::anyhow!("Failed to send channel open: {}", e)),
                        };
                        if !matches!(answer, Ok(true)) {
                            if let Some(command_tx) = command_tx.upgrade() {
                                let _ = command_tx
                                    .send(RouterCommand::ForgetChannel { channel_id })
                                    .await;
                            }
                        }
                        let _ = response_tx.send(answer);
                    });
                } else {
                    let _ =
                        response_tx.send(Err(anyhow::anyhow!("Actor not found: {}", target_id)));
                }
            }

            MessageCommand::ChannelMessage {
                channel_id,
                sender_id,
                message,
                response_tx,
            } => {
                // Look up channel state to find the other participant
                if let Some(channel_state) = channels.get(&channel_id) {
                    if !channel_state.is_open {
                        let _ = response_tx.send(Err(anyhow::anyhow!("Channel is closed")));
                        return;
                    }

                    // Determine the recipient (the OTHER participant)
                    let recipient_id = if sender_id == channel_state.initiator_id {
                        &channel_state.target_id
                    } else if sender_id == channel_state.target_id {
                        &channel_state.initiator_id
                    } else {
                        let _ = response_tx.send(Err(anyhow::anyhow!(
                            "Sender is not a participant in this channel"
                        )));
                        return;
                    };

                    // Route the message to the recipient
                    match recipient_id {
                        ChannelParticipant::Actor(actor_id) => {
                            if let Some(mailbox) = actors.get(actor_id) {
                                let msg = ActorMessage::ChannelMessage(ActorChannelMessage {
                                    channel_id,
                                    msg: message,
                                });
                                Self::deliver(mailbox, *actor_id, msg, sender, response_tx).await;
                            } else {
                                let _ = response_tx.send(Err(anyhow::anyhow!(
                                    "Recipient actor not found: {}",
                                    actor_id
                                )));
                            }
                        }
                        ChannelParticipant::External => {
                            // No external participants exist now that the management
                            // socket is gone; nothing to deliver to.
                            let _ = response_tx.send(Ok(()));
                        }
                    }
                } else {
                    let _ =
                        response_tx.send(Err(anyhow::anyhow!("Channel not found: {}", channel_id)));
                }
            }

            MessageCommand::ChannelClose {
                channel_id,
                sender_id,
                response_tx,
            } => {
                // Look up and remove channel state
                if let Some(channel_state) = channels.remove(&channel_id) {
                    // Verify sender is a participant
                    if sender_id != channel_state.initiator_id
                        && sender_id != channel_state.target_id
                    {
                        let _ = response_tx.send(Err(anyhow::anyhow!(
                            "Sender is not a participant in this channel"
                        )));
                        return;
                    }

                    // Notify the other participant
                    let other_participant = if sender_id == channel_state.initiator_id {
                        &channel_state.target_id
                    } else {
                        &channel_state.initiator_id
                    };

                    match other_participant {
                        ChannelParticipant::Actor(actor_id) => {
                            if let Some(mailbox) = actors.get(actor_id) {
                                let msg = ActorMessage::ChannelClose(ActorChannelClose {
                                    channel_id: channel_id.clone(),
                                });
                                info!("Router: Closed channel {}", channel_id);
                                Self::deliver(mailbox, *actor_id, msg, sender, response_tx).await;
                                return;
                            }
                        }
                        ChannelParticipant::External => {
                            // External participants receive close notifications via channel events
                        }
                    }

                    info!("Router: Closed channel {}", channel_id);
                    let _ = response_tx.send(Ok(()));
                } else {
                    let _ =
                        response_tx.send(Err(anyhow::anyhow!("Channel not found: {}", channel_id)));
                }
            }
        }
    }
}

/// Per-actor MessageServerHandler that provides actor-to-actor communication.
///
/// Architecture:
/// - Each actor gets its own handler instance (via create_instance)
/// - Actor calls register() to join the message router and start consumption
/// - Host functions send MessageCommand to the router for routing
/// - Mailbox consumption runs in background task, calling actor exports
///
/// Enables actors to:
/// - Send one-way messages
/// - Make request-response calls
/// - Open bidirectional channels
/// - Manage outstanding requests
#[derive(Clone)]
pub struct MessageServerHandler {
    // Reference to the global message router (external service)
    router: MessageRouter,

    // This actor's ID (set in setup_host_functions_composite via HandlerContext)
    actor_id: Option<TheaterId>,

    // Actor handle for calling export functions (set in setup, used by register())
    actor_handle: Arc<Mutex<Option<ActorHandle>>>,

    // Whether this actor has already registered
    is_registered: Arc<Mutex<bool>>,

    // Shutdown receiver for the consumption task (set in start(), used by register())
    shutdown_receiver: Arc<Mutex<Option<ShutdownReceiver>>>,

    // Shutdown receiver for setup() itself - ensures setup() can exit on shutdown
    // even if register() is never called
    setup_shutdown_receiver: Arc<Mutex<Option<ShutdownReceiver>>>,

    // Notifies setup() when register() takes the shutdown receiver
    registered_notify: Arc<Notify>,

    // Request-response tracking for this actor
    outstanding_requests: Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<Vec<u8>>>>>,

    permissions: Option<MessageServerPermissions>,

    // Who may message this actor
    config: MessageServerConfig,

    // Every actor's rule, shared by all instances (see `check_send`)
    recipients: Recipients,
}

impl MessageServerHandler {
    /// Create a new MessageServerHandler with a reference to the global router
    ///
    /// # Arguments
    /// * `permissions` - Optional permission restrictions
    /// * `router` - Reference to the global MessageRouter
    pub fn new(permissions: Option<MessageServerPermissions>, router: MessageRouter) -> Self {
        Self::with_config(permissions, router, MessageServerConfig::default())
    }

    /// A handler whose actors take messages as `config.senders` says, unless
    /// their manifest narrows it.
    pub fn with_config(
        permissions: Option<MessageServerPermissions>,
        router: MessageRouter,
        config: MessageServerConfig,
    ) -> Self {
        Self {
            router,
            actor_id: None,
            actor_handle: Arc::new(Mutex::new(None)),
            is_registered: Arc::new(Mutex::new(false)),
            shutdown_receiver: Arc::new(Mutex::new(None)),
            setup_shutdown_receiver: Arc::new(Mutex::new(None)),
            registered_notify: Arc::new(Notify::new()),
            outstanding_requests: Arc::new(Mutex::new(HashMap::new())),
            permissions,
            config,
            recipients: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Get the interface declarations for this handler.
    pub fn interfaces(&self) -> Vec<InterfaceImpl> {
        vec![message_server_interface()]
    }

    /// Process a message for this actor
    #[allow(clippy::type_complexity)]
    async fn process_actor_message(
        msg: ActorMessage,
        actor_handle: &ActorHandle,
        _outstanding_requests: &Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<Vec<u8>>>>>,
    ) -> Result<(), MessageServerError> {
        match msg {
            ActorMessage::Send(ActorSend { data }) => {
                // handle-send(message: list<u8>) — no-state; positional args
                let params = Value::Tuple(vec![bytes_to_value(data)]);
                actor_handle
                    .call_function(
                        "theater:simple/message-server-client.handle-send".to_string(),
                        params,
                    )
                    .await?;
            }
            ActorMessage::Request(ActorRequest { response_tx, data }) => {
                // handle-request(request-id: string, message: list<u8>) — no-state
                let request_id = Uuid::new_v4().to_string();
                let params = Value::Tuple(vec![Value::String(request_id), bytes_to_value(data)]);
                match actor_handle
                    .call_function(
                        "theater:simple/message-server-client.handle-request".to_string(),
                        params,
                    )
                    .await
                {
                    Ok(result) => {
                        // Return is result<option<list<u8>>, string> (no-state).
                        let _ = response_tx.send(request_outcome(&result));
                    }
                    Err(e) => {
                        // e.g. the actor has no handle-request export (FunctionNotFound):
                        // the requester gets the reason, and the actor keeps running (0278)
                        tracing::warn!("handle-request call failed: {:?}", e);
                        let _ = response_tx.send(Err(e.to_string()));
                    }
                }
            }
            ActorMessage::ChannelOpen(ActorChannelOpen {
                channel_id,
                initiator_id: _,
                response_tx,
                initial_msg,
            }) => {
                // handle-channel-open(channel-id: string, message: list<u8>) — no-state
                let params = Value::Tuple(vec![
                    Value::String(channel_id.to_string()),
                    bytes_to_value(initial_msg),
                ]);
                let result = actor_handle
                    .call_function(
                        "theater:simple/message-server-client.handle-channel-open".to_string(),
                        params,
                    )
                    .await?;
                // Return is result<channel-accept, string> (no-state); the ok
                // payload is the channel-accept record directly.
                let accepted = parse_channel_accept(&result);
                let _ = response_tx.send(Ok(accepted));
            }
            ActorMessage::ChannelMessage(ActorChannelMessage { channel_id, msg }) => {
                // handle-channel-message(channel-id: string, message: list<u8>) — no-state
                let params = Value::Tuple(vec![
                    Value::String(channel_id.to_string()),
                    bytes_to_value(msg),
                ]);
                actor_handle
                    .call_function(
                        "theater:simple/message-server-client.handle-channel-message".to_string(),
                        params,
                    )
                    .await?;
            }
            ActorMessage::ChannelClose(ActorChannelClose { channel_id }) => {
                // handle-channel-close(channel-id: string) — no-state
                let params = Value::Tuple(vec![Value::String(channel_id.to_string())]);
                actor_handle
                    .call_function(
                        "theater:simple/message-server-client.handle-channel-close".to_string(),
                        params,
                    )
                    .await?;
            }
            ActorMessage::ChannelInitiated(ActorChannelInitiated { .. }) => {
                // Channel initiated from this actor - nothing to do
            }
        }
        Ok(())
    }
}

impl Handler for MessageServerHandler {
    fn create_instance(
        &self,
        config: Option<&theater::config::actor_manifest::HandlerConfig>,
    ) -> Box<dyn Handler> {
        let mut config = match config {
            Some(c) => c.parse::<MessageServerConfig>().unwrap_or_else(|e| {
                tracing::warn!(
                    "invalid message-server handler config: {}; using default",
                    e
                );
                self.config.clone()
            }),
            None => self.config.clone(),
        };
        // A block without `senders` keeps this handler's rule.
        if config.senders.is_none() {
            config.senders = self.config.senders.clone();
        }
        // Mint fresh per-actor state; only the router (a Sender to the shared
        // router task) is copied across actors. Cloning `self` here would share
        // `is_registered` / `actor_handle` / `outstanding_requests` between
        // every actor in the process, so the first actor to register would be
        // the only one ever inserted into the router's actors map and every
        // later actor would short-circuit as "Already registered" and be
        // unreachable.
        let mut instance = MessageServerHandler::with_config(
            self.permissions.clone(),
            self.router.clone(),
            config,
        );
        instance.recipients = self.recipients.clone(); // shared across instances
        Box::new(instance)
    }

    fn set_permissions(&mut self, permissions: Option<&HandlerPermission>) {
        self.permissions = permissions.and_then(|p| p.message_server.clone());
    }

    fn check_child_config(
        &self,
        config: &theater::config::actor_manifest::HandlerConfig,
    ) -> Result<(), String> {
        let child = config
            .parse::<MessageServerConfig>()
            .map_err(|e| format!("invalid config: {}", e))?;
        self.config.check_child(&child)
    }

    fn name(&self) -> &str {
        "message-server"
    }

    fn imports(&self) -> Option<Vec<String>> {
        Some(
            self.interfaces()
                .iter()
                .map(|i| i.name().to_string())
                .collect(),
        )
    }

    fn exports(&self) -> Option<Vec<String>> {
        Some(vec!["theater:simple/message-server-client".to_string()])
    }

    fn interface_hashes(&self) -> Vec<(String, TypeHash)> {
        self.interfaces()
            .iter()
            .map(|i| (i.name().to_string(), i.hash()))
            .collect()
    }

    fn interfaces(&self) -> Vec<theater::pack_bridge::InterfaceImpl> {
        vec![message_server_interface()]
    }

    fn setup(
        &mut self,
        actor_handle: ActorHandle,
        _actor_instance: SharedActorInstance,
        shutdown_receiver: ShutdownReceiver,
        _event_rx: theater::handler::HandlerEventReceiver,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> {
        info!("Message server handler setup (passive mode)");

        // Store the actor_handle for use by register()
        {
            let mut handle_guard = self.actor_handle.lock().unwrap();
            *handle_guard = Some(actor_handle);
        }

        // Try to get setup_shutdown_receiver from setup_host_functions_composite
        let setup_receiver = {
            let mut guard = self.setup_shutdown_receiver.lock().unwrap();
            guard.take()
        };

        let registered_notify = self.registered_notify.clone();

        // Use either the setup receiver (from setup_host_functions_composite) or
        // the passed shutdown_receiver directly for setup
        let mut receiver_for_setup = match setup_receiver {
            Some(r) => {
                // We have a dedicated setup receiver, so store the passed one for register()
                let mut shutdown_guard = self.shutdown_receiver.lock().unwrap();
                if shutdown_guard.is_none() {
                    *shutdown_guard = Some(shutdown_receiver);
                }
                r
            }
            None => {
                // No setup receiver available, use the passed one directly
                shutdown_receiver
            }
        };

        // We also need access to the shutdown_receiver stored for register(),
        // so we can consume it if register() is never called and we get shutdown.
        let shutdown_receiver_for_register = self.shutdown_receiver.clone();
        let recipients = self.recipients.clone();
        let actor_id = self.actor_id;

        // Wait for register() to be called OR shutdown signal.
        // This ensures setup() can exit cleanly even if register() is never called.
        Box::pin(async move {
            tokio::select! {
                _ = registered_notify.notified() => {
                    info!("Message server handler: registered, setup complete");
                }
                _ = &mut receiver_for_setup.receiver => {
                    info!("Message server handler: shutdown before register, exiting setup");
                    if let Some(id) = actor_id {
                        recipients.lock().unwrap().remove(&id);
                    }
                    // IMPORTANT: Also consume the shutdown_receiver that was stored for register()
                    // to avoid blocking signal_shutdown(). If register() was never called,
                    // this receiver is sitting unconsumed and will block shutdown.
                    let register_receiver = shutdown_receiver_for_register.lock().unwrap().take();
                    if let Some(receiver) = register_receiver {
                        receiver.wait_for_shutdown().await;
                        info!("Message server handler: consumed register shutdown receiver");
                    }
                }
            }
            Ok(())
        })
    }

    // =========================================================================
    // Composite Integration
    // =========================================================================

    fn register_host_functions(
        &mut self,
        imports: &mut theater::pack_bridge::HostImports,
        ctx: &mut HandlerContext,
    ) -> anyhow::Result<()> {
        info!("Setting up message server host functions (Pack)");

        // Store the actor_id from context for use in start()
        if let Some(ref actor_id) = ctx.actor_id {
            self.actor_id = Some(*actor_id);
            // Record this actor's rule before anything else, so it is a
            // recipient with that rule even when another handler provides
            // its imports.
            self.recipients.lock().unwrap().insert(
                *actor_id,
                Recipient {
                    parent: ctx.parent_id,
                    senders: self.config.senders.clone(),
                },
            );
        }

        // Get shutdown receivers early - this is needed by register() which may be
        // called before the async setup() runs. This fixes the race condition where
        // an actor calls register() immediately in init before setup() has stored
        // the shutdown_receiver.
        //
        // We subscribe twice:
        // 1. One for register() to use in its consumption loop
        // 2. One for setup() to use so it can exit if register() is never called
        if let Some(shutdown_receiver) = ctx.subscribe_shutdown() {
            let mut guard = self.shutdown_receiver.lock().unwrap();
            *guard = Some(shutdown_receiver);
            info!("Message server handler: got shutdown receiver for register()");
        }
        if let Some(setup_shutdown_receiver) = ctx.subscribe_shutdown() {
            let mut guard = self.setup_shutdown_receiver.lock().unwrap();
            *guard = Some(setup_shutdown_receiver);
            info!("Message server handler: got shutdown receiver for setup()");
        }

        // Check if already satisfied
        if ctx.is_satisfied("theater:simple/message-server-host") {
            info!("theater:simple/message-server-host already satisfied, skipping");
            return Ok(());
        }

        // Without the capability every call is refused, `register` too, so
        // the actor never joins the router: it can neither send nor receive.
        if self.permissions.is_none() {
            theater::pack_bridge::define_refused(
                imports,
                &message_server_interface(),
                "permission denied: message-server capability not granted (permission_policy.message_server)",
            );
            ctx.mark_satisfied("theater:simple/message-server-host");
            return Ok(());
        }

        // Clone references for host function closures
        let router_for_register = self.router.clone();
        let router = self.router.clone();
        let router2 = self.router.clone();
        let router3 = self.router.clone();
        let router4 = self.router.clone();
        let router5 = self.router.clone();
        let outstanding_requests = self.outstanding_requests.clone();
        let outstanding_requests2 = self.outstanding_requests.clone();
        let outstanding_requests3 = self.outstanding_requests.clone();
        let recipients = self.recipients.clone();
        let recipients2 = self.recipients.clone();
        let recipients3 = self.recipients.clone();
        let recipients_for_register = self.recipients.clone();
        let waits = ctx.waits.clone();
        let waits2 = ctx.waits.clone();
        let waits3 = ctx.waits.clone();
        let waits4 = ctx.waits.clone();
        let waits5 = ctx.waits.clone();

        // For register() host function
        let actor_id_for_register = self.actor_id;
        let actor_handle_for_register = self.actor_handle.clone();
        let is_registered = self.is_registered.clone();
        let shutdown_receiver_for_register = self.shutdown_receiver.clone();
        let registered_notify_for_register = self.registered_notify.clone();
        let outstanding_requests_for_register = self.outstanding_requests.clone();

        // This actor's own id, captured for the channel host functions that
        // previously read it from `ctx.data().id`.
        let id = ctx
            .actor_id
            .ok_or_else(|| anyhow::anyhow!("actor_id not set in HandlerContext"))?;

        // register() -> result<(), string>
        // Registers with the message router and starts the consumption loop
        imports.define(
            "theater:simple/message-server-host",
            "register",
            pact_result_host_fn(move |_input: Value| {
                let router = router_for_register.clone();
                let actor_id = actor_id_for_register;
                let actor_handle_arc = actor_handle_for_register.clone();
                let is_registered = is_registered.clone();
                let shutdown_receiver_arc = shutdown_receiver_for_register.clone();
                let registered_notify = registered_notify_for_register.clone();
                let outstanding_requests = outstanding_requests_for_register.clone();
                let recipients = recipients_for_register.clone();

                async move {
                    let _ph = PhaseLog::new("message_server.register");
                    // Check if already registered
                    {
                        let mut registered = is_registered.lock().unwrap();
                        if *registered {
                            return Err(Value::String("Already registered".to_string()));
                        }
                        *registered = true;
                    }

                    let Some(actor_id) = actor_id else {
                        return Err(Value::String("No actor ID available".to_string()));
                    };

                    // Take the actor_handle and shutdown_receiver from storage
                    let actor_handle = {
                        let mut guard = actor_handle_arc.lock().unwrap();
                        guard.take()
                    };
                    let shutdown_receiver = {
                        let mut guard = shutdown_receiver_arc.lock().unwrap();
                        guard.take()
                    };

                    let Some(actor_handle) = actor_handle else {
                        return Err(Value::String("Actor handle not available - start() not called?".to_string()));
                    };
                    let Some(mut shutdown_receiver) = shutdown_receiver else {
                        return Err(Value::String("Shutdown receiver not available".to_string()));
                    };

                    // Notify setup() that we've taken the receiver
                    registered_notify.notify_one();

                    // Create mailbox channel and register with the router
                    let (mailbox_tx, mut mailbox_rx) = tokio::sync::mpsc::channel(100);
                    if let Err(e) = router.register_actor(actor_id, mailbox_tx).await {
                        return Err(Value::String(format!("Failed to register with router: {}", e)));
                    }

                    info!("Actor {} registered with message router", actor_id);

                    // Spawn background task for message consumption
                    let actor_id_for_task = actor_id;
                    let router_for_task = router.clone();
                    tokio::spawn(async move {
                        info!("Message consumption task started for actor {}", actor_id_for_task);

                        loop {
                            tokio::select! {
                                _ = &mut shutdown_receiver.receiver => {
                                    info!("Actor {} received shutdown signal", actor_id_for_task);
                                    break;
                                }
                                Some(msg) = mailbox_rx.recv() => {
                                    if let Err(e) = MessageServerHandler::process_actor_message(
                                        msg,
                                        &actor_handle,
                                        &outstanding_requests
                                    ).await {
                                        error!("Actor {}: Error processing message: {}", actor_id_for_task, e);
                                    }
                                }
                                else => {
                                    info!("Actor {} mailbox closed", actor_id_for_task);
                                    break;
                                }
                            }
                        }

                        // Unregister from router on shutdown
                        info!("Unregistering actor {} from message router", actor_id_for_task);
                        router_for_task.unregister_actor(actor_id_for_task).await;
                        recipients.lock().unwrap().remove(&actor_id_for_task);
                        info!("Message consumption task shutdown complete for actor {}", actor_id_for_task);
                    });

                    Ok(Value::Tuple(vec![]))
                }
            }),
        );

        // send(address: string, msg: list<u8>) -> result<_, string>
        imports.define(
            "theater:simple/message-server-host",
            "send",
            pact_result_host_fn(move |input: Value| {
                let router = router.clone();
                let sender = Sending {
                    actor_id: id,
                    waits: waits.clone(),
                };
                let recipients = recipients.clone();
                async move {
                    let _ph = PhaseLog::new("message_server.send");
                    let (address, msg) = parse_address_and_message(&input)?;

                    let target_id = match TheaterId::parse(&address) {
                        Ok(id) => id,
                        Err(e) => {
                            return Err(Value::String(format!("Failed to parse actor ID: {}", e)))
                        }
                    };
                    check_send(&recipients, id, target_id).map_err(Value::String)?;

                    let (response_tx, response_rx) = tokio::sync::oneshot::channel();
                    let command = MessageCommand::SendMessage {
                        target_id,
                        message: ActorMessage::Send(ActorSend { data: msg }),
                        response_tx,
                    };

                    if let Err(e) = router.route(command, Some(sender)).await {
                        return Err(Value::String(e.to_string()));
                    }

                    match response_rx.await {
                        Ok(Ok(())) => Ok(Value::Tuple(vec![])),
                        Ok(Err(e)) => Err(Value::String(e.to_string())),
                        Err(e) => Err(Value::String(e.to_string())),
                    }
                }
            }),
        );

        // request(address: string, msg: list<u8>) -> result<list<u8>, string>
        imports.define(
            "theater:simple/message-server-host",
            "request",
            pact_result_host_fn(move |input: Value| {
                let router = router2.clone();
                let waits = waits2.clone();
                let recipients = recipients2.clone();
                async move {
                    let _ph = PhaseLog::new("message_server.request");
                    let (address, msg) = parse_address_and_message(&input)?;

                    let target_id = match TheaterId::parse(&address) {
                        Ok(id) => id,
                        Err(e) => {
                            return Err(Value::String(format!("Failed to parse actor ID: {}", e)))
                        }
                    };
                    check_send(&recipients, id, target_id).map_err(Value::String)?;

                    // From here until the answer, for room in the mailbox included.
                    let _waiting = waits
                        .begin(id, target_id)
                        .await
                        .map_err(|e| Value::String(e.to_string()))?;
                    let (response_tx, response_rx) = tokio::sync::oneshot::channel();
                    let (cmd_response_tx, cmd_response_rx) = tokio::sync::oneshot::channel();

                    let command = MessageCommand::SendMessage {
                        target_id,
                        message: ActorMessage::Request(ActorRequest {
                            data: msg,
                            response_tx,
                        }),
                        response_tx: cmd_response_tx,
                    };

                    if let Err(e) = router.route_message(command).await {
                        return Err(Value::String(e.to_string()));
                    }

                    match cmd_response_rx.await {
                        Ok(Ok(())) => match response_rx.await {
                            Ok(Ok(response)) => Ok(Value::List {
                                elem_type: ValueType::U8,
                                items: response.into_iter().map(Value::U8).collect(),
                            }),
                            Ok(Err(why)) => Err(Value::String(why)),
                            Err(e) => Err(Value::String(e.to_string())),
                        },
                        Ok(Err(e)) => Err(Value::String(e.to_string())),
                        Err(e) => Err(Value::String(e.to_string())),
                    }
                }
            }),
        );

        // list-outstanding-requests() -> list<string>
        imports.define(
            "theater:simple/message-server-host",
            "list-outstanding-requests",
            plain_host_fn(move |_input: Value| {
                let outstanding_requests = outstanding_requests.clone();
                async move {
                    let _ph = PhaseLog::new("message_server.list_outstanding_requests");
                    let requests = outstanding_requests.lock().unwrap();
                    let ids: Vec<Value> =
                        requests.keys().map(|k| Value::String(k.clone())).collect();
                    Value::List {
                        elem_type: ValueType::String,
                        items: ids,
                    }
                }
            }),
        );

        // respond-to-request(request-id: string, response: list<u8>) -> result<_, string>
        imports.define(
            "theater:simple/message-server-host",
            "respond-to-request",
            pact_result_host_fn(move |input: Value| {
                let outstanding = outstanding_requests2.clone();
                async move {
                    let _ph = PhaseLog::new("message_server.respond_to_request");
                    let (request_id, response_data) = parse_request_id_and_data(&input)?;

                    let mut requests = outstanding.lock().unwrap();
                    if let Some(sender) = requests.remove(&request_id) {
                        match sender.send(response_data) {
                            Ok(_) => Ok(Value::Tuple(vec![])),
                            Err(e) => {
                                Err(Value::String(format!("Failed to send response: {:?}", e)))
                            }
                        }
                    } else {
                        Err(Value::String(format!(
                            "Request ID not found: {}",
                            request_id
                        )))
                    }
                }
            }),
        );

        // cancel-request(request-id: string) -> result<_, string>
        imports.define(
            "theater:simple/message-server-host",
            "cancel-request",
            pact_result_host_fn(move |input: Value| {
                let outstanding = outstanding_requests3.clone();
                async move {
                    let _ph = PhaseLog::new("message_server.cancel_request");
                    let request_id = parse_string(&input)?;

                    let mut requests = outstanding.lock().unwrap();
                    if requests.remove(&request_id).is_some() {
                        Ok(Value::Tuple(vec![]))
                    } else {
                        Err(Value::String(format!(
                            "Request ID not found: {}",
                            request_id
                        )))
                    }
                }
            }),
        );

        // open-channel(address: string, initial-msg: list<u8>) -> result<string, string>
        imports.define(
            "theater:simple/message-server-host",
            "open-channel",
            pact_result_host_fn(move |input: Value| {
                let router = router3.clone();
                let waits = waits3.clone();
                let recipients = recipients3.clone();
                async move {
                    let _ph = PhaseLog::new("message_server.open_channel");
                    let (address, initial_msg) = parse_address_and_message(&input)?;
                    let current_actor_id = id;

                    let target = match TheaterId::parse(&address) {
                        Ok(id) => id,
                        Err(e) => {
                            return Err(Value::String(format!("Failed to parse actor ID: {}", e)))
                        }
                    };
                    check_send(&recipients, current_actor_id, target).map_err(Value::String)?;
                    // Until the target accepts or refuses, as for a request.
                    let _waiting = waits
                        .begin(current_actor_id, target)
                        .await
                        .map_err(|e| Value::String(e.to_string()))?;
                    let target_id = ChannelParticipant::Actor(target);

                    let channel_id =
                        ChannelId::new(&ChannelParticipant::Actor(current_actor_id), &target_id);
                    let channel_id_str = channel_id.as_str().to_string();

                    let (response_tx, response_rx) = tokio::sync::oneshot::channel();
                    let command = MessageCommand::OpenChannel {
                        initiator_id: ChannelParticipant::Actor(current_actor_id),
                        target_id,
                        channel_id,
                        initial_message: initial_msg,
                        response_tx,
                    };

                    if let Err(e) = router.route_message(command).await {
                        return Err(Value::String(format!("Failed to send command: {}", e)));
                    }

                    match response_rx.await {
                        Ok(Ok(accepted)) => {
                            if accepted {
                                Ok(Value::String(channel_id_str))
                            } else {
                                Err(Value::String("Channel request rejected".to_string()))
                            }
                        }
                        Ok(Err(e)) => Err(Value::String(format!("Error opening channel: {}", e))),
                        Err(e) => Err(Value::String(format!("Failed to receive response: {}", e))),
                    }
                }
            }),
        );

        // send-on-channel(channel-id: string, msg: list<u8>) -> result<_, string>
        imports.define(
            "theater:simple/message-server-host",
            "send-on-channel",
            pact_result_host_fn(move |input: Value| {
                let router = router4.clone();
                let sender = Sending {
                    actor_id: id,
                    waits: waits4.clone(),
                };
                async move {
                    let _ph = PhaseLog::new("message_server.send_on_channel");
                    let (channel_id_str, msg) = parse_address_and_message(&input)?;
                    let sender_actor_id = id;

                    let channel_id = match ChannelId::parse(&channel_id_str) {
                        Ok(id) => id,
                        Err(e) => {
                            return Err(Value::String(format!("Failed to parse channel ID: {}", e)))
                        }
                    };

                    let (response_tx, response_rx) = tokio::sync::oneshot::channel();
                    let command = MessageCommand::ChannelMessage {
                        channel_id,
                        sender_id: ChannelParticipant::Actor(sender_actor_id),
                        message: msg,
                        response_tx,
                    };

                    if let Err(e) = router.route(command, Some(sender)).await {
                        return Err(Value::String(e.to_string()));
                    }

                    match response_rx.await {
                        Ok(Ok(())) => Ok(Value::Tuple(vec![])),
                        Ok(Err(e)) => Err(Value::String(e.to_string())),
                        Err(e) => Err(Value::String(e.to_string())),
                    }
                }
            }),
        );

        // close-channel(channel-id: string) -> result<_, string>
        imports.define(
            "theater:simple/message-server-host",
            "close-channel",
            pact_result_host_fn(move |input: Value| {
                let router = router5.clone();
                let sender = Sending {
                    actor_id: id,
                    waits: waits5.clone(),
                };
                async move {
                    let _ph = PhaseLog::new("message_server.close_channel");
                    let channel_id_str = parse_string(&input)?;
                    let sender_actor_id = id;

                    let channel_id = match ChannelId::parse(&channel_id_str) {
                        Ok(id) => id,
                        Err(e) => {
                            return Err(Value::String(format!("Failed to parse channel ID: {}", e)))
                        }
                    };

                    let (response_tx, response_rx) = tokio::sync::oneshot::channel();
                    let command = MessageCommand::ChannelClose {
                        channel_id,
                        sender_id: ChannelParticipant::Actor(sender_actor_id),
                        response_tx,
                    };

                    if let Err(e) = router.route(command, Some(sender)).await {
                        return Err(Value::String(e.to_string()));
                    }

                    match response_rx.await {
                        Ok(Ok(())) => Ok(Value::Tuple(vec![])),
                        Ok(Err(e)) => Err(Value::String(e.to_string())),
                        Err(e) => Err(Value::String(e.to_string())),
                    }
                }
            }),
        );

        ctx.mark_satisfied("theater:simple/message-server-host");
        info!("Message server host functions (Pack) set up successfully");
        Ok(())
    }

    fn supports_composite(&self) -> bool {
        true
    }
}

// Helper functions for building Value params for export calls

/// Convert a Vec<u8> to a Value::List of U8
fn bytes_to_value(data: Vec<u8>) -> Value {
    // one buffer, not a Value per byte; the same list<u8> on the wire (packr Value::Bytes, wisp 0157)
    Value::Bytes(data)
}

/// Parse the optional response bytes from a `handle-request` return.
///
/// In-module state (see message-server-client.pact): the callback no longer
/// threads actor state, so the return is `result<option<list<u8>>, string>` —
/// the decoded Value is `Result(Ok(<option<list<u8>>>))`, i.e. the ok payload is
/// the response option directly (no state slot, no response-tuple wrapper). An
/// `Err` (or any unexpected shape) yields `None`.
/// handle-request's result<option<list<u8>>, string> as the requester's answer:
/// ok(some(bytes)) is the bytes, ok(none) is no bytes, err(e) is e.
fn request_outcome(value: &Value) -> Result<Vec<u8>, String> {
    match value {
        Value::Result { value: Err(e), .. } => Err(match e.as_ref() {
            Value::String(s) => s.clone(),
            other => format!("{:?}", other),
        }),
        _ => Ok(parse_request_response(value).unwrap_or_default()),
    }
}

fn parse_request_response(value: &Value) -> Option<Vec<u8>> {
    let ok = match value {
        Value::Result {
            value: Ok(inner), ..
        } => inner.as_ref(),
        Value::Result { value: Err(_), .. } => return None,
        // Some internal paths hand back a bare value rather than a Result.
        other => other,
    };
    parse_option_bytes(ok)
}

/// Parse an option<list<u8>> Value into Option<Vec<u8>>
fn parse_option_bytes(value: &Value) -> Option<Vec<u8>> {
    match value {
        Value::Option {
            value: Some(inner), ..
        } => match inner.as_ref() {
            Value::Bytes(b) => Some(b.clone()),
            Value::List { items, .. } => Some(
                items
                    .iter()
                    .filter_map(|v| match v {
                        Value::U8(b) => Some(*b),
                        _ => None,
                    })
                    .collect(),
            ),
            _ => None,
        },
        _ => None,
    }
}

/// Parse a channel-accept record from `handle-channel-open`'s return Value.
///
/// In-module state (see message-server-client.pact): the callback no longer
/// threads actor state, so the return is `result<channel-accept, string>` — the
/// decoded Value is `Result(Ok(<channel-accept>))`, i.e. the ok payload is the
/// channel-accept record directly (no state slot, no wrapping tuple). An `Err`
/// (rejected/errored open) or any unexpected shape is treated as "not accepted"
/// — the safe default is to not open the channel.
///
/// channel-accept is `record { accepted: bool, message: option<list<u8>> }`,
/// encoded as a Tuple (or Record) in Pack's Graph ABI.
fn parse_channel_accept(value: &Value) -> bool {
    // Unwrap the result<...> wrapper (an Err = rejected open); the ok payload is
    // the channel-accept record directly.
    let accept_value = match value {
        Value::Result {
            value: Ok(inner), ..
        } => inner.as_ref(),
        Value::Result { value: Err(_), .. } => return false,
        // Some internal paths hand back a bare value rather than a Result.
        other => other,
    };

    // channel-accept as Tuple: [accepted: bool, message: option<list<u8>>]
    match accept_value {
        Value::Tuple(fields) if !fields.is_empty() => {
            matches!(&fields[0], Value::Bool(true))
        }
        // channel-accept as Record
        Value::Record { fields, .. } => {
            for (name, val) in fields {
                if name == "accepted" {
                    return matches!(val, Value::Bool(true));
                }
            }
            false
        }
        _ => false,
    }
}

// Helper functions for parsing Composite Value inputs (host function params)

fn parse_string(input: &Value) -> Result<String, Value> {
    match input {
        Value::String(s) => Ok(s.clone()),
        Value::Tuple(fields) if fields.len() == 1 => match &fields[0] {
            Value::String(s) => Ok(s.clone()),
            _ => Err(Value::String("Expected string".to_string())),
        },
        _ => Err(Value::String("Expected string".to_string())),
    }
}

fn parse_address_and_message(input: &Value) -> Result<(String, Vec<u8>), Value> {
    match input {
        Value::Tuple(fields) if fields.len() == 2 => {
            let address = match &fields[0] {
                Value::String(s) => s.clone(),
                _ => return Err(Value::String("Expected string for address".to_string())),
            };
            let msg = match &fields[1] {
                Value::Bytes(b) => b.clone(),
                Value::List { items, .. } => items
                    .iter()
                    .filter_map(|v| match v {
                        Value::U8(b) => Some(*b),
                        _ => None,
                    })
                    .collect::<Vec<u8>>(),
                _ => return Err(Value::String("Expected list<u8> for message".to_string())),
            };
            Ok((address, msg))
        }
        _ => Err(Value::String(
            "Expected tuple (address, message)".to_string(),
        )),
    }
}

fn parse_request_id_and_data(input: &Value) -> Result<(String, Vec<u8>), Value> {
    match input {
        Value::Tuple(fields) if fields.len() == 2 => {
            let request_id = match &fields[0] {
                Value::String(s) => s.clone(),
                _ => return Err(Value::String("Expected string for request_id".to_string())),
            };
            let data = match &fields[1] {
                Value::Bytes(b) => b.clone(),
                Value::List { items, .. } => items
                    .iter()
                    .filter_map(|v| match v {
                        Value::U8(b) => Some(*b),
                        _ => None,
                    })
                    .collect::<Vec<u8>>(),
                _ => return Err(Value::String("Expected list<u8> for data".to_string())),
            };
            Ok((request_id, data))
        }
        _ => Err(Value::String(
            "Expected tuple (request_id, data)".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- request_outcome and a request to an actor without handle-request (0278) ---

    #[test]
    fn request_outcome_maps_handle_request_results() {
        let some = Value::Result {
            ok_type: ValueType::Option(Box::new(ValueType::List(Box::new(ValueType::U8)))),
            err_type: ValueType::String,
            value: Ok(Box::new(Value::Option {
                inner_type: ValueType::List(Box::new(ValueType::U8)),
                value: Some(Box::new(Value::Bytes(b"pong".to_vec()))),
            })),
        };
        assert_eq!(request_outcome(&some), Ok(b"pong".to_vec()));
        let none = Value::Result {
            ok_type: ValueType::Option(Box::new(ValueType::List(Box::new(ValueType::U8)))),
            err_type: ValueType::String,
            value: Ok(Box::new(Value::Option {
                inner_type: ValueType::List(Box::new(ValueType::U8)),
                value: None,
            })),
        };
        assert_eq!(request_outcome(&none), Ok(vec![]));
        let err = Value::Result {
            ok_type: ValueType::Option(Box::new(ValueType::List(Box::new(ValueType::U8)))),
            err_type: ValueType::String,
            value: Err(Box::new(Value::String("no such thing".into()))),
        };
        assert_eq!(request_outcome(&err), Err("no such thing".to_string()));
    }

    /// The runtime answers a call to a missing export with FunctionNotFound (and
    /// keeps the actor running); the requester gets that reason, not empty bytes.
    #[tokio::test]
    async fn a_request_the_actor_cant_take_answers_the_requester_with_why() {
        use theater::actor::types::{ActorError, ActorOperation};
        let (op_tx, mut op_rx) = tokio::sync::mpsc::channel::<ActorOperation>(4);
        let (info_tx, _info_rx) = tokio::sync::mpsc::channel(4);
        let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(4);
        let handle = ActorHandle::new(op_tx, info_tx, ctrl_tx);
        tokio::spawn(async move {
            if let Some(ActorOperation::CallFunctionPack {
                name, response_tx, ..
            }) = op_rx.recv().await
            {
                let _ = response_tx.send(Err(ActorError::FunctionNotFound(name)));
            }
        });
        let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
        MessageServerHandler::process_actor_message(
            ActorMessage::Request(ActorRequest {
                response_tx: resp_tx,
                data: b"ping".to_vec(),
            }),
            &handle,
            &Arc::new(Mutex::new(HashMap::new())),
        )
        .await
        .unwrap();
        let answer = resp_rx.await.unwrap();
        let why = answer.expect_err("a request the actor can't take must answer with an error");
        assert!(why.contains("handle-request"), "{}", why);
    }

    // --- parse_channel_accept -------------------------------------------------

    /// Wrap an ok-body in `result<_, string>` the way call_function returns it.
    fn ok_result(inner: Value) -> Value {
        Value::Result {
            ok_type: ValueType::Tuple(vec![]),
            err_type: ValueType::String,
            value: Ok(Box::new(inner)),
        }
    }

    /// channel-accept record encoded as a Tuple [accepted, message].
    fn channel_accept_tuple(accepted: bool) -> Value {
        Value::Tuple(vec![
            Value::Bool(accepted),
            Value::Option {
                inner_type: ValueType::List(Box::new(ValueType::U8)),
                value: None,
            },
        ])
    }

    /// The real shape since client interfaces stopped threading state (#196):
    /// handle-channel-open returns result<channel-accept, string>.
    #[test]
    fn channel_accept_accepted() {
        assert!(parse_channel_accept(&ok_result(channel_accept_tuple(true))));
    }

    #[test]
    fn channel_accept_rejected() {
        assert!(!parse_channel_accept(&ok_result(channel_accept_tuple(
            false
        ))));
    }

    #[test]
    fn channel_accept_record_encoding() {
        let accept = Value::Record {
            type_name: "channel-accept".to_string(),
            fields: vec![
                ("accepted".to_string(), Value::Bool(true)),
                (
                    "message".to_string(),
                    Value::Option {
                        inner_type: ValueType::List(Box::new(ValueType::U8)),
                        value: None,
                    },
                ),
            ],
        };
        assert!(parse_channel_accept(&ok_result(accept)));
    }

    #[test]
    fn channel_accept_err_is_rejected() {
        let v = Value::Result {
            ok_type: ValueType::Tuple(vec![]),
            err_type: ValueType::String,
            value: Err(Box::new(Value::String("nope".to_string()))),
        };
        assert!(!parse_channel_accept(&v));
    }

    #[test]
    fn channel_accept_bare_value() {
        // Some internal paths hand back the channel-accept without a Result.
        assert!(parse_channel_accept(&channel_accept_tuple(true)));
        assert!(!parse_channel_accept(&channel_accept_tuple(false)));
    }

    #[test]
    fn channel_accept_garbage_is_rejected() {
        assert!(!parse_channel_accept(&Value::Bool(true)));
        assert!(!parse_channel_accept(&Value::Tuple(vec![])));
    }

    #[tokio::test]
    async fn test_message_server_handler_creation() {
        let router = MessageRouter::new();
        let handler = MessageServerHandler::new(None, router);

        assert_eq!(handler.name(), "message-server");
        assert_eq!(
            handler.imports(),
            Some(vec!["theater:simple/message-server-host".to_string()])
        );
        assert_eq!(
            handler.exports(),
            Some(vec!["theater:simple/message-server-client".to_string()])
        );
    }

    #[tokio::test]
    async fn test_message_server_handler_clone() {
        let router = MessageRouter::new();
        let handler = MessageServerHandler::new(None, router);

        let cloned = handler.create_instance(None);
        assert_eq!(cloned.name(), "message-server");
    }

    /// Regression: two handlers minted from the same base must have disjoint
    /// per-actor state, or the first actor to `register()` in a process will
    /// short-circuit every subsequent actor as "Already registered" and leave
    /// them out of the router's actors map — unreachable by peer id.
    #[tokio::test]
    async fn test_new_produces_disjoint_per_actor_state() {
        let router = MessageRouter::new();
        let a = MessageServerHandler::new(None, router.clone());
        let b = MessageServerHandler::new(None, router.clone());

        assert!(!Arc::ptr_eq(&a.is_registered, &b.is_registered));
        assert!(!Arc::ptr_eq(&a.actor_handle, &b.actor_handle));
        assert!(!Arc::ptr_eq(
            &a.outstanding_requests,
            &b.outstanding_requests
        ));
        assert!(!Arc::ptr_eq(&a.shutdown_receiver, &b.shutdown_receiver));
        assert!(!Arc::ptr_eq(
            &a.setup_shutdown_receiver,
            &b.setup_shutdown_receiver
        ));
        assert!(!Arc::ptr_eq(&a.registered_notify, &b.registered_notify));
    }

    #[test]
    fn test_message_server_interface_hash_determinism() {
        let interface1 = message_server_interface();
        let interface2 = message_server_interface();
        assert_eq!(interface1.hash(), interface2.hash());
    }

    #[tokio::test]
    async fn test_message_server_handler_interface_hashes() {
        let router = MessageRouter::new();
        let handler = MessageServerHandler::new(None, router);

        let hashes = handler.interface_hashes();
        assert_eq!(hashes.len(), 1);
        assert_eq!(hashes[0].0, "theater:simple/message-server-host");

        // Hash should be non-zero
        assert!(!hashes[0].1.as_bytes().iter().all(|&b| b == 0));
    }

    fn send_to(target_id: TheaterId, n: u8) -> (MessageCommand, oneshot::Receiver<Result<()>>) {
        let (response_tx, response_rx) = oneshot::channel();
        let command = MessageCommand::SendMessage {
            target_id,
            message: ActorMessage::Send(ActorSend { data: vec![n] }),
            response_tx,
        };
        (command, response_rx)
    }

    /// One actor's full mailbox holds up its own senders and nobody else's, and
    /// what waits for room arrives in the order it was routed.
    #[tokio::test]
    async fn a_full_mailbox_only_holds_up_its_own_senders() {
        let router = MessageRouter::new();
        let (full, open) = (TheaterId::generate(), TheaterId::generate());
        let (full_tx, mut full_rx) = tokio::sync::mpsc::channel(1);
        let (open_tx, _open_rx) = tokio::sync::mpsc::channel(1);
        router.register_actor(full, full_tx).await.unwrap();
        router.register_actor(open, open_tx).await.unwrap();

        let mut answers = Vec::new();
        for n in 0..50 {
            let (command, answer) = send_to(full, n);
            router.route_message(command).await.unwrap();
            answers.push(answer);
        }
        let (command, answer) = send_to(open, 0);
        router.route_message(command).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), answer)
            .await
            .expect("held up by another actor's mailbox")
            .unwrap()
            .unwrap();

        for n in 0..50 {
            match full_rx.recv().await {
                Some(ActorMessage::Send(ActorSend { data })) => assert_eq!(data, [n]),
                other => panic!("{other:?}"),
            }
        }
        for answer in answers {
            answer.await.unwrap().unwrap();
        }
    }

    /// A sender waiting for room hears if the actor stops.
    #[tokio::test]
    async fn a_waiting_send_errs_when_the_actor_stops() {
        let router = MessageRouter::new();
        let id = TheaterId::generate();
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        router.register_actor(id, tx).await.unwrap();
        let (command, first) = send_to(id, 0);
        router.route_message(command).await.unwrap();
        first.await.unwrap().unwrap();
        let (command, second) = send_to(id, 1);
        router.route_message(command).await.unwrap();
        drop(rx);
        let why = second.await.unwrap().unwrap_err().to_string();
        assert!(why.contains("stopped"), "{why}");
    }

    fn recipients(entries: &[(TheaterId, Option<TheaterId>, Option<Vec<&str>>)]) -> Recipients {
        let map = entries
            .iter()
            .map(|(id, parent, senders)| {
                (
                    *id,
                    Recipient {
                        parent: *parent,
                        senders: senders
                            .as_ref()
                            .map(|v| v.iter().map(|s| s.to_string()).collect()),
                    },
                )
            })
            .collect();
        Arc::new(Mutex::new(map))
    }

    #[test]
    fn senders_rule_is_checked_on_the_target() {
        let [parent, open, locked, kids, child, grandchild, stranger] =
            std::array::from_fn(|_| TheaterId::generate());
        let fixed = TheaterId::generate();
        let fixed_s = fixed.to_string();
        let r = recipients(&[
            (parent, None, Some(vec!["children"])),
            (open, None, None),
            (locked, Some(parent), Some(vec![])),
            (kids, None, Some(vec!["children", fixed_s.as_str()])),
            (child, Some(kids), Some(vec![])),
            (grandchild, Some(child), Some(vec![])),
            (stranger, None, None),
        ]);
        let ok = |from, to| check_send(&r, from, to).is_ok();

        // No rule, or no entry at all: any actor.
        assert!(ok(stranger, open));
        assert!(ok(stranger, TheaterId::generate()));
        // []: no actor but the spawner.
        assert!(ok(parent, locked), "the spawner may always send");
        let e = check_send(&r, stranger, locked).unwrap_err();
        assert!(
            e.contains("accepts messages from: no actor (only the host)"),
            "{e}"
        );
        assert!(e.contains(&stranger.to_string()), "{e}");
        // "children": direct children only, and a listed id.
        assert!(ok(child, kids));
        assert!(!ok(grandchild, kids));
        assert!(ok(fixed, kids));
        let e = check_send(&r, stranger, kids).unwrap_err();
        assert!(
            e.contains(&format!("accepts messages from: children, {fixed}")),
            "{e}"
        );
        assert!(ok(locked, parent));
        assert!(!ok(grandchild, locked));
    }

    #[test]
    fn child_senders_may_only_narrow_the_spawner_rule() {
        let rule = |v: Option<Vec<&str>>| MessageServerConfig {
            senders: v.map(|v| v.into_iter().map(String::from).collect()),
        };
        assert!(rule(None).check_child(&rule(Some(vec!["any"]))).is_ok());
        assert!(rule(Some(vec!["any"])).check_child(&rule(None)).is_ok());

        let spawner = rule(Some(vec!["children"]));
        assert!(spawner.check_child(&rule(Some(vec![]))).is_ok());
        assert!(spawner.check_child(&rule(Some(vec!["children"]))).is_ok());
        assert!(spawner.check_child(&rule(Some(vec!["spawner"]))).is_ok());
        assert!(
            spawner.check_child(&rule(None)).is_ok(),
            "unset keeps the spawner's rule"
        );
        let e = spawner.check_child(&rule(Some(vec!["any"]))).unwrap_err();
        assert!(e.contains("senders entry \"any\""), "{e}");
    }

    /// Register `instance` as actor `id` (with `parent`), as the runtime does.
    fn register(instance: &mut Box<dyn Handler>, id: TheaterId, parent: Option<TheaterId>) {
        let mut ctx = HandlerContext::new();
        ctx.actor_id = Some(id);
        ctx.parent_id = parent;
        instance
            .register_host_functions(&mut theater::pack_bridge::HostImports::new(), &mut ctx)
            .unwrap();
    }

    #[tokio::test]
    async fn a_block_without_senders_keeps_the_host_rule() {
        let host = MessageServerHandler::with_config(
            None,
            MessageRouter::new(),
            MessageServerConfig {
                senders: Some(vec![]),
            },
        );
        let bare = theater::config::actor_manifest::HandlerConfig::unit("message-server");
        let (id, other) = (TheaterId::generate(), TheaterId::generate());
        register(&mut host.create_instance(Some(&bare)), id, None);
        let e = check_send(&host.recipients, other, id).unwrap_err();
        assert!(e.contains("no actor (only the host)"), "{e}");
    }

    #[tokio::test]
    async fn a_bare_block_under_a_host_with_no_rule_takes_any_sender() {
        let host = MessageServerHandler::new(None, MessageRouter::new());
        let bare = theater::config::actor_manifest::HandlerConfig::unit("message-server");
        let id = TheaterId::generate();
        register(&mut host.create_instance(Some(&bare)), id, None);
        assert!(check_send(&host.recipients, TheaterId::generate(), id).is_ok());
    }

    #[tokio::test]
    async fn a_bare_block_under_a_locked_spawner_inherits_its_rule() {
        let host = MessageServerHandler::new(None, MessageRouter::new());
        let bare = theater::config::actor_manifest::HandlerConfig::unit("message-server");
        let (spawner_id, child_id, other) = (
            TheaterId::generate(),
            TheaterId::generate(),
            TheaterId::generate(),
        );
        let mut spawner =
            host.create_instance(Some(&theater::config::actor_manifest::HandlerConfig::new(
                "message-server",
                MessageServerConfig {
                    senders: Some(vec![]),
                },
            )));
        register(&mut spawner, spawner_id, None);
        spawner
            .check_child_config(&bare)
            .expect("a bare block is accepted under []");
        register(
            &mut spawner.create_instance(Some(&bare)),
            child_id,
            Some(spawner_id),
        );
        assert!(check_send(&host.recipients, spawner_id, child_id).is_ok());
        let e = check_send(&host.recipients, other, child_id).unwrap_err();
        assert!(e.contains("no actor (only the host)"), "{e}");
        let wider = theater::config::actor_manifest::HandlerConfig::new(
            "message-server",
            MessageServerConfig {
                senders: Some(vec!["any".to_string()]),
            },
        );
        assert!(spawner.check_child_config(&wider).is_err());
    }
}
