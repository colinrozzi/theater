//! Theater Runtime Handler
//!
//! The runtime CONTROL interface `theater:simple/runtime`: spawn, inspect, and
//! drive actors, plus system-wide control. Actor lifecycle is a runtime
//! primitive — there is no separate supervisor handler and no view scope; the
//! runtime is flat and every op names its target actor by id.
//!
//! - `spawn` / `spawn-and-wait` — create an actor (setup + init) (mutate or children)
//! - `spawn-with` — the same, with options: watch the child from its first event,
//!   and answer without waiting for its init (mutate or children)
//! - `list-actors` — every actor in the runtime (inspect), or its own children (children)
//! - `get-actor-status` / `-state` / `-manifest` (id) — live single-actor reads (inspect, or children for its own)
//! - `stop-actor` / `kill-actor` (id) — lifecycle control (mutate, or children for its own)
//! - `shutdown-runtime` — shut the whole runtime down (mutate)
//! - `subscribe-to-spawns` / `unsubscribe-from-spawns` — observe the actor
//!   population: every actor spawned anywhere is delivered to this actor's
//!   `handle-actor-spawn` export (births only; a death rides that actor's own
//!   chain subscription via `lifecycle.monitor`). (inspect)
//!
//! Capability-gated by RuntimePermissions { inspect, mutate, children }.
//! `children` (0284) is control over the actor's own children only: it may
//! spawn, and stop / kill / inspect the ids its handler spawned, never another
//! actor and never shutdown-runtime. The runtime core stays flat: the set of
//! children lives in the handler instance bound to the actor. A child leaves it
//! when stopped or killed through the handler, or when a call finds it has
//! exited. In a manifest: `[permission_policy.runtime]` with
//! `config = { inspect = false, mutate = false, children = true }`.
//!
//! The set lives only in memory. After the parent restarts it is empty, so the
//! parent can no longer stop or inspect children it started before: it fails
//! safe (it can act on no one), and those children run until they end or the
//! daemon restarts. Theater doesn't stop a parent's children when the parent
//! stops (docs/messaging-and-lifecycle-behavior.md §2.3); a child that should
//! end with its parent links to it (`lifecycle.link`).

use serde::{Deserialize, Serialize};
use theater::actor::handle::ActorHandle;
use theater::actor::runtime::ActorRuntimeError;
use theater::actor::types::ActorError;
use theater::chain::ChainEvent;
use theater::config::permissions::RuntimePermissions;
use theater::events::lifecycle::{ActorLifecycleEvent, TerminationCause};
use theater::events::{decode_chain_event_payload, ChainEventPayload};
use theater::handler::{Handler, HandlerContext, MonitorFn, SharedActorInstance};
use theater::messages::{default_init_state, TheaterCommand};
use theater::shutdown::ShutdownReceiver;
use theater::utils::{resolve_reference, resolve_reference_cached, ResourceCache};
use theater::ManifestConfig;
use theater::SpawnError;

use theater::pack_bridge::{
    pact_result_host_fn, parse_pact, InterfaceImpl, Pattern, TypeHash, Value, ValueType,
};

use anyhow::Result;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use theater::id::TheaterId;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, info};

/// Configuration for the runtime CONTROL handler (theater:simple/runtime).
/// Runtime-wide control plane (spawn/inspect/drive any actor); capability-gated
/// by RuntimePermissions { inspect, mutate }. No fields today.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RuntimeHostConfig {}

/// Embedded runtime.pact file content
const RUNTIME_PACT: &str = include_str!("../runtime.pact");

fn runtime_interface() -> InterfaceImpl {
    let pact = parse_pact(RUNTIME_PACT).expect("embedded runtime.pact should be valid");
    InterfaceImpl::from_pact(&pact)
}

/// Interface error for `theater:simple/runtime` — mirrors the `runtime-error`
/// pact variant. A normal Rust enum used with `?` throughout the ops; the single
/// `From<RuntimeError> for Value` below is the only place a pact error value is
/// built. Tags match the declaration order in runtime.pact.
#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    /// `theater_tx.send` or a response `recv` failed — the runtime's command
    /// channel is closed, i.e. the runtime is shutting down.
    #[error("runtime unavailable (shutting down)")]
    RuntimeUnavailable,
    #[error("actor not found: {0}")]
    ActorNotFound(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("spawn failed: {0}")]
    SpawnFailed(SpawnFailure),
    /// Opaque runtime op error not yet structured. The LAST resort: the runtime
    /// failed an op with an error we can't yet classify because it crosses the
    /// command boundary as a string.
    #[error("internal error: {0}")]
    Internal(String),
}

/// Why a spawn failed — the structured payload of `runtime-error.spawn-failed`.
/// Every distinguishable way a `spawn`/`spawn-and-wait` can fail gets its own
/// case so the calling actor can react to the cause instead of substring-
/// matching a string. `Display` detail is preserved as the payload.
#[derive(Debug, Error)]
pub enum SpawnFailure {
    /// The manifest string could not be decoded, loaded, or parsed.
    #[error("bad manifest: {0}")]
    BadManifest(String),
    /// The actor's wasm bytes could not be fetched/loaded.
    #[error("wasm fetch failed: {0}")]
    WasmFetch(String),
    /// Building the actor's handler registry from its manifest failed.
    #[error("handler registry build failed: {0}")]
    HandlerRegistry(String),
    /// The wasm module failed to instantiate (bad binary, unresolved host
    /// import, PIC/packr-version skew).
    #[error("wasm invalid: {0}")]
    WasmInvalid(String),
    /// An imported interface's hash did not match the host's implementation.
    #[error("interface mismatch: {0}")]
    InterfaceMismatch(String),
    /// No handler provides an interface the actor imports (missing grant?).
    #[error("missing interface: {0}")]
    MissingInterface(String),
    /// The actor exports no `__pack_types` metadata — not a valid Pack actor.
    #[error("missing interface metadata: {0}")]
    MissingMetadata(String),
    /// The actor's `init` export returned an error or trapped.
    #[error("init failed: {0}")]
    InitFailed(String),
    /// (spawn-and-wait) the child actor panicked while we waited for it.
    #[error("child panicked: {0}")]
    ChildPanicked(String),
    /// The child was stopped by something else, while spawn-and-wait waited for
    /// it or before spawn-with could start it.
    #[error("child stopped externally: {0}")]
    ChildStopped(String),
    /// (spawn-and-wait) the child did not complete within the timeout.
    #[error("timeout: {0}")]
    Timeout(String),
    /// A spawn-time host-internal failure the actor can't act on. Detail preserved.
    #[error("internal: {0}")]
    Internal(String),
}

impl From<SpawnFailure> for Value {
    fn from(e: SpawnFailure) -> Value {
        let (tag, case, m) = match e {
            SpawnFailure::BadManifest(m) => (0, "bad-manifest", m),
            SpawnFailure::WasmFetch(m) => (1, "wasm-fetch", m),
            SpawnFailure::HandlerRegistry(m) => (2, "handler-registry", m),
            SpawnFailure::WasmInvalid(m) => (3, "wasm-invalid", m),
            SpawnFailure::InterfaceMismatch(m) => (4, "interface-mismatch", m),
            SpawnFailure::MissingInterface(m) => (5, "missing-interface", m),
            SpawnFailure::MissingMetadata(m) => (6, "missing-metadata", m),
            SpawnFailure::InitFailed(m) => (7, "init-failed", m),
            SpawnFailure::ChildPanicked(m) => (8, "child-panicked", m),
            SpawnFailure::ChildStopped(m) => (9, "child-stopped", m),
            SpawnFailure::Timeout(m) => (10, "timeout", m),
            SpawnFailure::Internal(m) => (11, "internal", m),
        };
        Value::Variant {
            type_name: "spawn-failure".to_string(),
            case_name: case.to_string(),
            tag,
            payload: vec![Value::String(m)],
        }
    }
}

/// Map the runtime's structured spawn failure onto a `spawn-failure` cause. Each
/// distinguishable runtime cause becomes its own case; only genuinely
/// host-internal conditions fall back to `internal`, detail preserved.
impl From<SpawnError> for SpawnFailure {
    fn from(e: SpawnError) -> SpawnFailure {
        match e {
            SpawnError::HandlerRegistry(m) => SpawnFailure::HandlerRegistry(m),
            SpawnError::SetupChannelClosed => SpawnFailure::Internal(
                "actor setup task ended without reporting a result".to_string(),
            ),
            SpawnError::Init(err) => SpawnFailure::InitFailed(err.to_string()),
            SpawnError::Setup(setup) => {
                let detail = setup.to_string();
                match setup {
                    ActorRuntimeError::WasmInstantiationFailed { .. } => {
                        SpawnFailure::WasmInvalid(detail)
                    }
                    ActorRuntimeError::InterfaceHashMismatch { .. } => {
                        SpawnFailure::InterfaceMismatch(detail)
                    }
                    ActorRuntimeError::NoHandlerForInterface { .. } => {
                        SpawnFailure::MissingInterface(detail)
                    }
                    ActorRuntimeError::MissingInterfaceMetadata { .. } => {
                        SpawnFailure::MissingMetadata(detail)
                    }
                    ActorRuntimeError::FunctionTypeCacheFailed { .. }
                    | ActorRuntimeError::ActorInstanceNotFound { .. }
                    | ActorRuntimeError::ActorPhaseError { .. }
                    | ActorRuntimeError::ActorError(_)
                    | ActorRuntimeError::UnknownError(_) => SpawnFailure::Internal(detail),
                }
            }
        }
    }
}

/// The single translation from the Rust error to the `runtime-error` pact
/// variant. Tags match the declaration order in runtime.pact.
impl From<RuntimeError> for Value {
    fn from(e: RuntimeError) -> Value {
        let (tag, case, payload) = match e {
            RuntimeError::PermissionDenied(m) => (0, "permission-denied", vec![Value::String(m)]),
            RuntimeError::RuntimeUnavailable => (1, "runtime-unavailable", vec![]),
            RuntimeError::ActorNotFound(m) => (2, "actor-not-found", vec![Value::String(m)]),
            RuntimeError::InvalidArgument(m) => (3, "invalid-argument", vec![Value::String(m)]),
            RuntimeError::SpawnFailed(sf) => (4, "spawn-failed", vec![Value::from(sf)]),
            RuntimeError::Internal(m) => (5, "internal", vec![Value::String(m)]),
        };
        Value::Variant {
            type_name: "runtime-error".to_string(),
            case_name: case.to_string(),
            tag,
            payload,
        }
    }
}

/// Enforce the runtime capability. `mutate` = spawn/stop/kill/shutdown;
/// otherwise inspect (list/get/subscribe). Default-deny when the capability is
/// absent.
fn require(perms: &Option<RuntimePermissions>, mutate: bool) -> Result<(), RuntimeError> {
    let p = perms
        .as_ref()
        .ok_or_else(|| RuntimeError::PermissionDenied("runtime capability not granted".into()))?;
    let granted = if mutate { p.mutate } else { p.inspect };
    if granted {
        Ok(())
    } else {
        Err(RuntimeError::PermissionDenied(format!(
            "runtime '{}' capability not granted",
            if mutate { "mutate" } else { "inspect" }
        )))
    }
}

/// The ids this actor's runtime handler spawned (0284): what a `children`
/// grant may stop, kill and inspect. A child leaves the set when it is stopped
/// or killed through the handler, or when a call finds it has exited.
type Children = Arc<Mutex<HashSet<TheaterId>>>;

/// Whether this actor may spawn only the host's built-in packages
fn built_in_only(perms: &Option<RuntimePermissions>) -> bool {
    perms.as_ref().is_some_and(|p| p.built_in_only)
}

/// Enforce spawn / spawn-and-wait / spawn-with: `mutate`, or `children`.
fn require_spawn(perms: &Option<RuntimePermissions>) -> Result<(), RuntimeError> {
    let p = perms
        .as_ref()
        .ok_or_else(|| RuntimeError::PermissionDenied("runtime capability not granted".into()))?;
    if p.mutate || p.children {
        Ok(())
    } else {
        Err(RuntimeError::PermissionDenied(
            "runtime 'mutate' or 'children' capability not granted".into(),
        ))
    }
}

/// Enforce a call on one actor. `mutate` (stop / kill) or `inspect` (get-*)
/// covers any actor; `children` covers only an id in `children`.
fn require_target(
    perms: &Option<RuntimePermissions>,
    mutate: bool,
    children: &Children,
    target: TheaterId,
) -> Result<(), RuntimeError> {
    if let Some(p) = perms {
        if (mutate && p.mutate) || (!mutate && p.inspect) {
            return Ok(());
        }
        if p.children {
            return if children.lock().unwrap().contains(&target) {
                Ok(())
            } else {
                Err(RuntimeError::PermissionDenied(format!(
                    "{} is not a child of this actor: the runtime 'children' capability \
                     covers only the actors it spawned",
                    target
                )))
            };
        }
    }
    require(perms, mutate)
}

/// [`ensure_exists`], and a child found gone leaves `children`.
async fn ensure_live(
    theater_tx: &mpsc::UnboundedSender<TheaterCommand>,
    children: &Children,
    target: TheaterId,
) -> Result<(), RuntimeError> {
    let live = ensure_exists(theater_tx, target).await;
    if let Err(RuntimeError::ActorNotFound(_)) = &live {
        children.lock().unwrap().remove(&target);
    }
    live
}

/// Parse a wire `actor-id` (a string) into a TheaterId.
fn parse_actor_id(id: &str) -> Result<TheaterId, RuntimeError> {
    id.parse()
        .map_err(|e| RuntimeError::InvalidArgument(format!("invalid actor id '{}': {}", id, e)))
}

/// Fetch the runtime's actor list: (id, name, parent-id).
async fn get_actors(
    theater_tx: &mpsc::UnboundedSender<TheaterCommand>,
) -> Result<Vec<(TheaterId, String, Option<TheaterId>)>, RuntimeError> {
    let (tx, rx) = oneshot::channel();
    theater_tx
        .send(TheaterCommand::GetActors { response_tx: tx })
        .map_err(|_| RuntimeError::RuntimeUnavailable)?;
    match rx.await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(RuntimeError::Internal(e.to_string())),
        Err(_) => Err(RuntimeError::RuntimeUnavailable),
    }
}

/// Err with `actor-not-found` unless `target` is a live actor. The runtime is
/// flat (no view), so an absent target is honestly not-found.
async fn ensure_exists(
    theater_tx: &mpsc::UnboundedSender<TheaterCommand>,
    target: TheaterId,
) -> Result<(), RuntimeError> {
    if get_actors(theater_tx)
        .await?
        .iter()
        .any(|(id, _, _)| *id == target)
    {
        Ok(())
    } else {
        Err(RuntimeError::ActorNotFound(target.to_string()))
    }
}

type SpawnEvent = (TheaterId, String, Option<TheaterId>);

/// The RuntimeHandler exposes the runtime CONTROL interface to a granted actor.
///
/// Per-actor instantiation goes through [`Self::fresh`] (via `create_instance`)
/// so each actor gets its own spawn-event channel.
#[derive(Clone)]
pub struct RuntimeHandler {
    event_tx: mpsc::Sender<SpawnEvent>,
    event_rx: Arc<Mutex<Option<mpsc::Receiver<SpawnEvent>>>>,
    /// Optional shared URL-bytes cache. When present, spawns whose manifest sets
    /// `static_package = true` fetch the wasm through this cache instead of
    /// re-resolving every time.
    resource_cache: Option<Arc<ResourceCache>>,
    /// Package names the host serves from its own bytes (see
    /// [`RuntimeHandler::with_built_in`]).
    built_in: Arc<Vec<BuiltIn>>,
    permissions: Option<RuntimePermissions>,
    /// The ids this instance spawned, for a `children` grant. Never shared
    /// between actors: [`Self::fresh`] starts each instance empty.
    children: Children,
}

/// A package name and the wasm the host serves for it, so a manifest can name
/// the host's own component instead of a file or URL.
#[derive(Clone)]
struct BuiltIn {
    name: String,
    wasm: Arc<Vec<u8>>,
}

impl RuntimeHandler {
    pub fn new(_config: RuntimeHostConfig, permissions: Option<RuntimePermissions>) -> Self {
        let (event_tx, event_rx) = mpsc::channel(1024);
        Self {
            event_tx,
            event_rx: Arc::new(Mutex::new(Some(event_rx))),
            resource_cache: None,
            built_in: Arc::new(Vec::new()),
            permissions,
            children: Children::default(),
        }
    }

    /// Wire in a shared `ResourceCache` so spawns whose manifest has
    /// `static_package = true` skip the wasm-bytes fetch on repeat calls.
    pub fn with_resource_cache(mut self, cache: Arc<ResourceCache>) -> Self {
        self.resource_cache = Some(cache);
        self
    }

    /// Serve `wasm` for any spawn whose manifest has `package = name`, before
    /// any cache, file or URL lookup and whatever `static_package` says. A host
    /// uses this to let actors spawn its own embedded components by name, so
    /// a child always runs the bytes the host was built with. Call it once per
    /// package; a name given again replaces its bytes.
    pub fn with_built_in(mut self, name: impl Into<String>, wasm: Arc<Vec<u8>>) -> Self {
        let name = name.into();
        let mut all: Vec<BuiltIn> = self
            .built_in
            .iter()
            .filter(|b| b.name != name)
            .cloned()
            .collect();
        all.push(BuiltIn { name, wasm });
        self.built_in = Arc::new(all);
        self
    }

    fn fresh(&self) -> Self {
        let (event_tx, event_rx) = mpsc::channel(1024);
        Self {
            event_tx,
            event_rx: Arc::new(Mutex::new(Some(event_rx))),
            resource_cache: self.resource_cache.clone(),
            built_in: self.built_in.clone(),
            permissions: self.permissions.clone(),
            children: Children::default(),
        }
    }
}

impl Handler for RuntimeHandler {
    fn create_instance(
        &self,
        _config: Option<&theater::config::actor_manifest::HandlerConfig>,
    ) -> Box<dyn Handler> {
        Box::new(self.fresh())
    }

    fn set_permissions(
        &mut self,
        permissions: Option<&theater::config::permissions::HandlerPermission>,
    ) {
        // Bake in this actor's granted runtime capability (the gate reads
        // self.permissions). `None` -> default-deny.
        self.permissions = permissions.and_then(|p| p.runtime.clone());
    }

    fn name(&self) -> &str {
        "runtime"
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
        Some(vec!["theater:simple/runtime-handlers".to_string()])
    }

    fn interface_hashes(&self) -> Vec<(String, TypeHash)> {
        self.interfaces()
            .iter()
            .map(|i| (i.name().to_string(), i.hash()))
            .collect()
    }

    fn interfaces(&self) -> Vec<InterfaceImpl> {
        vec![runtime_interface()]
    }

    fn register_host_functions(
        &mut self,
        imports: &mut theater::pack_bridge::HostImports,
        ctx: &mut HandlerContext,
    ) -> anyhow::Result<()> {
        info!("Setting up runtime (control) host functions (Pack)");
        if ctx.is_satisfied("theater:simple/runtime") {
            info!("theater:simple/runtime already satisfied by another handler, skipping");
            return Ok(());
        }

        let event_tx = self.event_tx.clone();
        let permissions = self.permissions.clone();
        let resource_cache = self.resource_cache.clone();
        let built_in = self.built_in.clone();
        let children = self.children.clone();
        let id = ctx
            .actor_id
            .ok_or_else(|| anyhow::anyhow!("actor_id not set in HandlerContext"))?;
        let theater_tx = ctx
            .theater_tx
            .clone()
            .ok_or_else(|| anyhow::anyhow!("theater_tx not set in HandlerContext"))?;

        // spawn: func(manifest, init-state, wasm-bytes) -> result<string, runtime-error>  (mutate or children)
        imports.define(
            "theater:simple/runtime",
            "spawn",
            pact_result_host_fn({
                let permissions = permissions.clone();
                let children = children.clone();
                let resource_cache = resource_cache.clone();
                let built_in = built_in.clone();
                let theater_tx = theater_tx.clone();
                move |input: Value| {
                    let permissions = permissions.clone();
                    let children = children.clone();
                    let resource_cache = resource_cache.clone();
                    let built_in = built_in.clone();
                    let theater_tx = theater_tx.clone();
                    async move {
                        require_spawn(&permissions)?;
                        let (manifest_path, init_state_override, provided_wasm_bytes) = match input
                        {
                            Value::Tuple(mut args) if args.len() == 3 => {
                                let wasm_bytes = parse_optional_bytes(&args[2]);
                                let init_state_override = match args.remove(1) {
                                    Value::Option { value: None, .. } => None,
                                    Value::Option {
                                        value: Some(inner), ..
                                    } => Some(*inner),
                                    _ => {
                                        return Err(Value::from(RuntimeError::InvalidArgument(
                                            "init-state must be option<value>".to_string(),
                                        )))
                                    }
                                };
                                let manifest = match args.remove(0) {
                                    Value::String(s) => s,
                                    _ => {
                                        return Err(Value::from(RuntimeError::InvalidArgument(
                                            "invalid manifest argument".to_string(),
                                        )))
                                    }
                                };
                                (manifest, init_state_override, wasm_bytes)
                            }
                            _ => {
                                return Err(Value::from(RuntimeError::InvalidArgument(
                                    "expected (manifest, option<value>, option<list<u8>>)"
                                        .to_string(),
                                )))
                            }
                        };

                        let manifest = load_manifest(&manifest_path).await?;
                        let wasm_bytes = resolve_wasm(
                            &manifest,
                            provided_wasm_bytes,
                            &built_in,
                            resource_cache.as_deref(),
                            built_in_only(&permissions),
                        )
                        .await?;

                        let name = Some(manifest.name.clone());
                        let init_state = resolve_init_state(init_state_override, &manifest);
                        let (response_tx, response_rx) = oneshot::channel();
                        let cmd = TheaterCommand::SpawnActor {
                            wasm_bytes,
                            name,
                            manifest: Some(manifest),
                            init_state,
                            response_tx,
                            subscription_tx: None,
                            // This actor is spawned by the calling actor.
                            parent_id: Some(id),
                        };
                        if theater_tx.send(cmd).is_err() {
                            return Err(Value::from(RuntimeError::RuntimeUnavailable));
                        }
                        match response_rx.await {
                            Ok(Ok(actor_id)) => {
                                children.lock().unwrap().insert(actor_id);
                                Ok(Value::String(actor_id.to_string()))
                            }
                            Ok(Err(e)) => Err(Value::from(RuntimeError::SpawnFailed(
                                SpawnFailure::from(e),
                            ))),
                            Err(_) => Err(Value::from(RuntimeError::RuntimeUnavailable)),
                        }
                    }
                }
            }),
        );

        // spawn-and-wait: func(manifest, init-state, wasm-bytes, timeout-ms) -> result<option<list<u8>>, runtime-error>  (mutate or children)
        imports.define(
            "theater:simple/runtime",
            "spawn-and-wait",
            pact_result_host_fn({
                let permissions = permissions.clone();
                let children = children.clone();
                let resource_cache = resource_cache.clone();
                let built_in = built_in.clone();
                let theater_tx = theater_tx.clone();
                move |input: Value| {
                    let permissions = permissions.clone();
                    let children = children.clone();
                    let resource_cache = resource_cache.clone();
                    let built_in = built_in.clone();
                    let theater_tx = theater_tx.clone();
                    async move {
                        require_spawn(&permissions)?;
                        let (manifest_path, init_state_override, provided_wasm_bytes, timeout_ms) = match input {
                            Value::Tuple(mut args) if args.len() == 4 => {
                                let timeout_ms = parse_optional_u64(&args[3]);
                                let wasm_bytes = parse_optional_bytes(&args[2]);
                                let init_state_override = match args.remove(1) {
                                    Value::Option { value: None, .. } => None,
                                    Value::Option { value: Some(inner), .. } => Some(*inner),
                                    _ => return Err(Value::from(RuntimeError::InvalidArgument("init-state must be option<value>".to_string()))),
                                };
                                let manifest = match args.remove(0) {
                                    Value::String(s) => s,
                                    _ => return Err(Value::from(RuntimeError::InvalidArgument("invalid manifest argument".to_string()))),
                                };
                                (manifest, init_state_override, wasm_bytes, timeout_ms)
                            }
                            _ => return Err(Value::from(RuntimeError::InvalidArgument("expected (manifest, option<value>, option<list<u8>>, option<u64>)".to_string()))),
                        };

                        let manifest = load_manifest(&manifest_path).await?;
                        let wasm_bytes = resolve_wasm(&manifest, provided_wasm_bytes, &built_in, resource_cache.as_deref(), built_in_only(&permissions)).await?;

                        // Subscribe to the child's chain AT SPAWN (subscription_tx
                        // registers before init, so the terminal event can't be
                        // missed).
                        let (ev_tx, mut ev_rx) = mpsc::channel::<(TheaterId, ChainEvent)>(64);
                        let name = Some(manifest.name.clone());
                        let init_state = resolve_init_state(init_state_override, &manifest);
                        let (response_tx, response_rx) = oneshot::channel();
                        let cmd = TheaterCommand::SpawnActor {
                            wasm_bytes,
                            name,
                            manifest: Some(manifest),
                            init_state,
                            response_tx,
                            subscription_tx: Some(ev_tx),
                            parent_id: Some(id),
                        };
                        if theater_tx.send(cmd).is_err() {
                            return Err(Value::from(RuntimeError::RuntimeUnavailable));
                        }

                        let actor_id = match response_rx.await {
                            Ok(Ok(id)) => id,
                            Ok(Err(e)) => return Err(Value::from(RuntimeError::SpawnFailed(SpawnFailure::from(e)))),
                            Err(_) => return Err(Value::from(RuntimeError::RuntimeUnavailable)),
                        };
                        // a child while it runs; it leaves the set when the wait ends
                        children.lock().unwrap().insert(actor_id);

                        // Drain the child's chain until its terminal event, then
                        // map the cause to spawn-and-wait's result.
                        let await_terminal = async {
                            while let Some((_, event)) = ev_rx.recv().await {
                                match decode_chain_event_payload(&event.data) {
                                    Some(ChainEventPayload::Lifecycle(
                                        ActorLifecycleEvent::Terminated { cause },
                                    )) => return Some(cause),
                                    _ => continue,
                                }
                            }
                            None
                        };
                        let wait_result = if let Some(ms) = timeout_ms {
                            tokio::time::timeout(Duration::from_millis(ms), await_terminal).await
                        } else {
                            Ok(await_terminal.await)
                        };

                        children.lock().unwrap().remove(&actor_id);
                        match wait_result {
                            Ok(Some(TerminationCause::Completed { final_state })) => {
                                Ok(option_bytes_to_value(final_state))
                            }
                            Ok(Some(TerminationCause::Panicked { error })) => {
                                Err(Value::from(RuntimeError::SpawnFailed(SpawnFailure::ChildPanicked(format!("child actor {} panicked: {}", actor_id, error)))))
                            }
                            Ok(Some(cause)) => {
                                Err(Value::from(RuntimeError::SpawnFailed(SpawnFailure::ChildStopped(format!("child actor {} was stopped ({:?})", actor_id, cause)))))
                            }
                            Ok(None) => {
                                Err(Value::from(RuntimeError::Internal(format!("child actor {} chain closed before terminating", actor_id))))
                            }
                            Err(_) => {
                                let (stop_tx, _) = oneshot::channel();
                                let _ = theater_tx.send(TheaterCommand::StopActor {
                                    actor_id,
                                    response_tx: stop_tx,
                                });
                                Err(Value::from(RuntimeError::SpawnFailed(SpawnFailure::Timeout(format!("timeout waiting for child actor {} to complete", actor_id)))))
                            }
                        }
                    }
                }
            }),
        );

        // spawn-with: func(manifest, init-state, wasm-bytes, options) -> result<string, runtime-error>  (mutate or children)
        imports.define(
            "theater:simple/runtime",
            "spawn-with",
            pact_result_host_fn({
                let permissions = permissions.clone();
                let children = children.clone();
                let resource_cache = resource_cache.clone();
                let built_in = built_in.clone();
                let theater_tx = theater_tx.clone();
                let monitor = ctx.monitor.clone();
                move |input: Value| {
                    let permissions = permissions.clone();
                    let children = children.clone();
                    let resource_cache = resource_cache.clone();
                    let built_in = built_in.clone();
                    let theater_tx = theater_tx.clone();
                    let monitor = monitor.clone();
                    async move {
                        require_spawn(&permissions)?;
                        let args = parse_spawn_with(input)?;
                        // Before anything is spawned: a watch that can't be had
                        // leaves nothing behind.
                        let watch = match args.filter {
                            None => None,
                            Some(filter) => match monitor.get() {
                                Some(monitor) => Some((monitor, filter)),
                                None => {
                                    return Err(Value::from(RuntimeError::PermissionDenied(
                                        "monitor: this actor has no lifecycle handler".into(),
                                    )))
                                }
                            },
                        };

                        let manifest = load_manifest(&args.manifest).await?;
                        let wasm_bytes = resolve_wasm(
                            &manifest,
                            args.wasm_bytes,
                            &built_in,
                            resource_cache.as_deref(),
                            built_in_only(&permissions),
                        )
                        .await?;
                        let init_state = resolve_init_state(args.init_state, &manifest);

                        // In a task of its own, so that it's done to the end
                        // even if the caller is killed meanwhile: a child that
                        // was set up gets its init.
                        let (child, init) = tokio::spawn(set_up_and_init(
                            theater_tx,
                            children.clone(),
                            id,
                            manifest,
                            wasm_bytes,
                            init_state,
                            watch,
                        ))
                        .await
                        .map_err(|e| RuntimeError::Internal(e.to_string()))??;
                        if args.wait {
                            if let Err(e) = init.await {
                                children.lock().unwrap().remove(&child);
                                return Err(Value::from(RuntimeError::SpawnFailed(
                                    SpawnFailure::InitFailed(e.to_string()),
                                )));
                            }
                        } else {
                            // An init that fails ends the child, which is how
                            // the caller hears, if it watches.
                            tokio::spawn(async move {
                                if let Err(e) = init.await {
                                    error!("Actor {} init failed: {}", child, e);
                                }
                            });
                        }
                        Ok(Value::String(child.to_string()))
                    }
                }
            }),
        );

        // list-actors: func() -> result<list<actor-info>, runtime-error>  (inspect: all; children: its own)
        imports.define(
            "theater:simple/runtime",
            "list-actors",
            pact_result_host_fn({
                let permissions = permissions.clone();
                let children = children.clone();
                let theater_tx = theater_tx.clone();
                move |_input: Value| {
                    let permissions = permissions.clone();
                    let children = children.clone();
                    let theater_tx = theater_tx.clone();
                    async move {
                        // inspect lists every actor; children alone, only its own
                        // (and a child that has exited leaves the set)
                        let only_children = match &permissions {
                            Some(p) if p.inspect => false,
                            Some(p) if p.children => true,
                            _ => {
                                require(&permissions, false)?;
                                false
                            }
                        };
                        let mut actors = get_actors(&theater_tx).await?;
                        if only_children {
                            let mut mine = children.lock().unwrap();
                            mine.retain(|c| actors.iter().any(|(id, _, _)| id == c));
                            actors.retain(|(id, _, _)| mine.contains(id));
                        }
                        let items: Vec<Value> = actors
                            .iter()
                            .map(|(id, name, parent)| Value::Record {
                                type_name: "actor-info".to_string(),
                                fields: vec![
                                    ("id".to_string(), Value::String(id.to_string())),
                                    ("name".to_string(), Value::String(name.clone())),
                                    (
                                        "parent-id".to_string(),
                                        Value::Option {
                                            inner_type: ValueType::String,
                                            value: parent
                                                .map(|p| Box::new(Value::String(p.to_string()))),
                                        },
                                    ),
                                ],
                            })
                            .collect();
                        Ok::<Value, Value>(Value::List {
                            elem_type: ValueType::Record("actor-info".to_string()),
                            items,
                        })
                    }
                }
            }),
        );

        // get-actor-status: func(id) -> result<string, runtime-error>  (inspect, or children for its own)
        imports.define(
            "theater:simple/runtime",
            "get-actor-status",
            pact_result_host_fn({
                let permissions = permissions.clone();
                let children = children.clone();
                let theater_tx = theater_tx.clone();
                move |input: Value| {
                    let permissions = permissions.clone();
                    let children = children.clone();
                    let theater_tx = theater_tx.clone();
                    async move {
                        let target = parse_target(input)?;
                        require_target(&permissions, false, &children, target)?;
                        ensure_live(&theater_tx, &children, target).await?;
                        let (rtx, rrx) = oneshot::channel();
                        theater_tx
                            .send(TheaterCommand::GetActorStatus {
                                actor_id: target,
                                response_tx: rtx,
                            })
                            .map_err(|_| RuntimeError::RuntimeUnavailable)?;
                        match rrx.await {
                            Ok(Ok(status)) => Ok(Value::String(format!("{:?}", status))),
                            Ok(Err(e)) => Err(Value::from(RuntimeError::Internal(e.to_string()))),
                            Err(_) => Err(Value::from(RuntimeError::RuntimeUnavailable)),
                        }
                    }
                }
            }),
        );

        // get-actor-state: func(id) -> result<option<list<u8>>, runtime-error>  (inspect, or children for its own)
        imports.define(
            "theater:simple/runtime",
            "get-actor-state",
            pact_result_host_fn({
                let permissions = permissions.clone();
                let children = children.clone();
                let theater_tx = theater_tx.clone();
                move |input: Value| {
                    let permissions = permissions.clone();
                    let children = children.clone();
                    let theater_tx = theater_tx.clone();
                    async move {
                        let target = parse_target(input)?;
                        require_target(&permissions, false, &children, target)?;
                        ensure_live(&theater_tx, &children, target).await?;
                        let (rtx, rrx) = oneshot::channel();
                        theater_tx
                            .send(TheaterCommand::GetActorState {
                                actor_id: target,
                                response_tx: rtx,
                            })
                            .map_err(|_| RuntimeError::RuntimeUnavailable)?;
                        match rrx.await {
                            Ok(Ok(state)) => Ok(state),
                            Ok(Err(e)) => Err(Value::from(RuntimeError::Internal(e.to_string()))),
                            Err(_) => Err(Value::from(RuntimeError::RuntimeUnavailable)),
                        }
                    }
                }
            }),
        );

        // get-actor-manifest: func(id) -> result<string, runtime-error>  (inspect, or children for its own)
        imports.define(
            "theater:simple/runtime",
            "get-actor-manifest",
            pact_result_host_fn({
                let permissions = permissions.clone();
                let children = children.clone();
                let theater_tx = theater_tx.clone();
                move |input: Value| {
                    let permissions = permissions.clone();
                    let children = children.clone();
                    let theater_tx = theater_tx.clone();
                    async move {
                        let target = parse_target(input)?;
                        require_target(&permissions, false, &children, target)?;
                        ensure_live(&theater_tx, &children, target).await?;
                        let (rtx, rrx) = oneshot::channel();
                        theater_tx
                            .send(TheaterCommand::GetActorManifest {
                                actor_id: target,
                                response_tx: rtx,
                            })
                            .map_err(|_| RuntimeError::RuntimeUnavailable)?;
                        match rrx.await {
                            Ok(Ok(m)) => {
                                serde_json::to_string(&m).map(Value::String).map_err(|e| {
                                    RuntimeError::Internal(format!("serialize manifest: {}", e))
                                        .into()
                                })
                            }
                            Ok(Err(e)) => Err(Value::from(RuntimeError::Internal(e.to_string()))),
                            Err(_) => Err(Value::from(RuntimeError::RuntimeUnavailable)),
                        }
                    }
                }
            }),
        );

        // get-actor-grants: func(id) -> result<string, runtime-error>  (inspect, or children for its own)
        imports.define(
            "theater:simple/runtime",
            "get-actor-grants",
            pact_result_host_fn({
                let permissions = permissions.clone();
                let children = children.clone();
                let theater_tx = theater_tx.clone();
                move |input: Value| {
                    let permissions = permissions.clone();
                    let children = children.clone();
                    let theater_tx = theater_tx.clone();
                    async move {
                        let target = parse_target(input)?;
                        require_target(&permissions, false, &children, target)?;
                        ensure_live(&theater_tx, &children, target).await?;
                        let (rtx, rrx) = oneshot::channel();
                        theater_tx
                            .send(TheaterCommand::GetActorGrants {
                                actor_id: target,
                                response_tx: rtx,
                            })
                            .map_err(|_| RuntimeError::RuntimeUnavailable)?;
                        match rrx.await {
                            Ok(Some(g)) => {
                                serde_json::to_string(&g).map(Value::String).map_err(|e| {
                                    RuntimeError::Internal(format!("serialize grants: {}", e))
                                        .into()
                                })
                            }
                            Ok(None) => {
                                Err(Value::from(RuntimeError::ActorNotFound(target.to_string())))
                            }
                            Err(_) => Err(Value::from(RuntimeError::RuntimeUnavailable)),
                        }
                    }
                }
            }),
        );

        // stop-actor: func(id) -> result<_, runtime-error>  (mutate, or children for its own; graceful)
        imports.define(
            "theater:simple/runtime",
            "stop-actor",
            pact_result_host_fn({
                let permissions = permissions.clone();
                let children = children.clone();
                let theater_tx = theater_tx.clone();
                move |input: Value| {
                    let permissions = permissions.clone();
                    let children = children.clone();
                    let theater_tx = theater_tx.clone();
                    async move {
                        let target = parse_target(input)?;
                        require_target(&permissions, true, &children, target)?;
                        ensure_live(&theater_tx, &children, target).await?;
                        let (rtx, rrx) = oneshot::channel();
                        theater_tx
                            .send(TheaterCommand::StopActor {
                                actor_id: target,
                                response_tx: rtx,
                            })
                            .map_err(|_| RuntimeError::RuntimeUnavailable)?;
                        match rrx.await {
                            Ok(Ok(())) => {
                                children.lock().unwrap().remove(&target);
                                Ok(Value::Tuple(vec![]))
                            }
                            Ok(Err(e)) => Err(Value::from(RuntimeError::Internal(e.to_string()))),
                            Err(_) => Err(Value::from(RuntimeError::RuntimeUnavailable)),
                        }
                    }
                }
            }),
        );

        // kill-actor: func(id) -> result<_, runtime-error>  (mutate, or children for its own; force)
        imports.define(
            "theater:simple/runtime",
            "kill-actor",
            pact_result_host_fn({
                let permissions = permissions.clone();
                let children = children.clone();
                let theater_tx = theater_tx.clone();
                move |input: Value| {
                    let permissions = permissions.clone();
                    let children = children.clone();
                    let theater_tx = theater_tx.clone();
                    async move {
                        let target = parse_target(input)?;
                        require_target(&permissions, true, &children, target)?;
                        ensure_live(&theater_tx, &children, target).await?;
                        let (rtx, rrx) = oneshot::channel();
                        theater_tx
                            .send(TheaterCommand::TerminateActor {
                                actor_id: target,
                                response_tx: rtx,
                            })
                            .map_err(|_| RuntimeError::RuntimeUnavailable)?;
                        match rrx.await {
                            Ok(Ok(())) => {
                                children.lock().unwrap().remove(&target);
                                Ok(Value::Tuple(vec![]))
                            }
                            Ok(Err(e)) => Err(Value::from(RuntimeError::Internal(e.to_string()))),
                            Err(_) => Err(Value::from(RuntimeError::RuntimeUnavailable)),
                        }
                    }
                }
            }),
        );

        // shutdown-runtime: func() -> result<_, runtime-error>  (mutate)
        imports.define(
            "theater:simple/runtime",
            "shutdown-runtime",
            pact_result_host_fn({
                let permissions = permissions.clone();
                let theater_tx = theater_tx.clone();
                move |_input: Value| {
                    let permissions = permissions.clone();
                    let theater_tx = theater_tx.clone();
                    async move {
                        require(&permissions, true)?;
                        if theater_tx.send(TheaterCommand::ShutdownRuntime).is_err() {
                            return Err(Value::from(RuntimeError::RuntimeUnavailable));
                        }
                        Ok(Value::Tuple(vec![]))
                    }
                }
            }),
        );

        // subscribe-to-spawns: func() -> result<_, runtime-error>  (inspect)
        imports.define(
            "theater:simple/runtime",
            "subscribe-to-spawns",
            pact_result_host_fn({
                let event_tx = event_tx.clone();
                let permissions = permissions.clone();
                let theater_tx = theater_tx.clone();
                move |_input: Value| {
                    let event_tx = event_tx.clone();
                    let permissions = permissions.clone();
                    let theater_tx = theater_tx.clone();
                    async move {
                        require(&permissions, false)?;
                        if theater_tx
                            .send(TheaterCommand::SubscribeToSpawns { event_tx })
                            .is_err()
                        {
                            return Err(Value::from(RuntimeError::RuntimeUnavailable));
                        }
                        Ok(Value::Tuple(vec![]))
                    }
                }
            }),
        );

        // unsubscribe-from-spawns: func() -> result<_, runtime-error>  (inspect)
        imports.define(
            "theater:simple/runtime",
            "unsubscribe-from-spawns",
            pact_result_host_fn({
                let event_tx = event_tx.clone();
                let permissions = permissions.clone();
                let theater_tx = theater_tx.clone();
                move |_input: Value| {
                    let event_tx = event_tx.clone();
                    let permissions = permissions.clone();
                    let theater_tx = theater_tx.clone();
                    async move {
                        require(&permissions, false)?;
                        if theater_tx
                            .send(TheaterCommand::UnsubscribeFromSpawns { event_tx })
                            .is_err()
                        {
                            return Err(Value::from(RuntimeError::RuntimeUnavailable));
                        }
                        Ok(Value::Tuple(vec![]))
                    }
                }
            }),
        );

        ctx.mark_satisfied("theater:simple/runtime");
        Ok(())
    }

    fn supports_composite(&self) -> bool {
        true
    }

    fn setup(
        &mut self,
        actor_handle: ActorHandle,
        actor_instance: SharedActorInstance,
        mut shutdown_receiver: ShutdownReceiver,
        _event_rx: theater::handler::HandlerEventReceiver,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> {
        info!("Runtime (control) handler setup");
        let event_rx_opt = self.event_rx.lock().unwrap().take();

        Box::pin(async move {
            let Some(mut event_rx) = event_rx_opt else {
                info!("Runtime handler has no receiver (cloned instance), not starting");
                shutdown_receiver.wait_for_shutdown().await;
                return Ok(());
            };

            // Does the actor implement the spawn-notification export?
            let has_spawn = {
                let mut instance_guard = actor_instance.write().await;
                if let Some(instance) = instance_guard.as_mut() {
                    instance
                        .has_export("theater:simple/runtime-handlers", "handle-actor-spawn")
                        .await
                        .unwrap_or(false)
                } else {
                    false
                }
            };

            loop {
                tokio::select! {
                    Some((id, name, parent)) = event_rx.recv() => {
                        if has_spawn {
                            let params = Value::Tuple(vec![
                                Value::String(id.to_string()),
                                Value::String(name),
                                Value::Option {
                                    inner_type: ValueType::String,
                                    value: parent.map(|p| Box::new(Value::String(p.to_string()))),
                                },
                            ]);
                            if let Err(e) = actor_handle
                                .call_function(
                                    "theater:simple/runtime-handlers.handle-actor-spawn".to_string(),
                                    params,
                                )
                                .await
                            {
                                error!("handle-actor-spawn failed: {}", e);
                            }
                        }
                    }
                    _ = &mut shutdown_receiver.receiver => {
                        debug!("Runtime handler shutdown");
                        break;
                    }
                }
            }
            Ok(())
        })
    }
}

/// Parse the single `id` string argument (an actor id) from a call.
fn parse_target(input: Value) -> Result<TheaterId, Value> {
    match input {
        Value::String(s) => parse_actor_id(&s).map_err(Value::from),
        _ => Err(Value::from(RuntimeError::InvalidArgument(
            "expected actor id string".to_string(),
        ))),
    }
}

/// Set a child up, watch it, then call its init: its chain is empty until then,
/// so the watch misses nothing. Once this returns, init is first in the child's
/// queue, whoever calls it next. What it returns is the child, and init's result
/// to come.
async fn set_up_and_init(
    theater_tx: mpsc::UnboundedSender<TheaterCommand>,
    children: Children,
    parent: TheaterId,
    manifest: ManifestConfig,
    wasm_bytes: Vec<u8>,
    init_state: Value,
    watch: Option<(Arc<MonitorFn>, Pattern)>,
) -> Result<
    (
        TheaterId,
        impl Future<Output = Result<Value, ActorError>> + Send,
    ),
    RuntimeError,
> {
    let (response_tx, response_rx) = oneshot::channel();
    theater_tx
        .send(TheaterCommand::SetupActor {
            wasm_bytes,
            name: Some(manifest.name.clone()),
            manifest: Some(manifest),
            init_state: default_init_state(),
            response_tx,
            subscription_tx: None,
            parent_id: Some(parent),
        })
        .map_err(|_| RuntimeError::RuntimeUnavailable)?;
    let child = response_rx
        .await
        .map_err(|_| RuntimeError::RuntimeUnavailable)?
        .map_err(|e| RuntimeError::SpawnFailed(SpawnFailure::from(e)))?;

    // Anything with the grant may stop it already.
    let stopped = |why: String| {
        RuntimeError::SpawnFailed(SpawnFailure::ChildStopped(format!(
            "actor {child} was stopped before its init: {why}"
        )))
    };
    if let Some((monitor, filter)) = watch {
        if let Err(why) = monitor(child, filter).await {
            // The child is gone, or the caller is: then it goes too, as it
            // would wait for an init for good.
            let (response_tx, _) = oneshot::channel();
            let _ = theater_tx.send(TheaterCommand::TerminateActor {
                actor_id: child,
                response_tx,
            });
            return Err(stopped(why));
        }
    }
    let (handle_tx, handle_rx) = oneshot::channel();
    theater_tx
        .send(TheaterCommand::GetActorHandle {
            actor_id: child,
            response_tx: handle_tx,
        })
        .map_err(|_| RuntimeError::RuntimeUnavailable)?;
    let handle = handle_rx
        .await
        .map_err(|_| RuntimeError::RuntimeUnavailable)?
        .ok_or_else(|| stopped("it is gone".into()))?;
    let init = handle
        .init(child, init_state)
        .await
        .map_err(|e| stopped(e.to_string()))?;
    children.lock().unwrap().insert(child);
    Ok((child, init))
}

/// `spawn-with`'s arguments.
struct SpawnWith {
    manifest: String,
    init_state: Option<Value>,
    wasm_bytes: Option<Vec<u8>>,
    /// `options.monitor`
    filter: Option<Pattern>,
    /// `options.wait`
    wait: bool,
}

fn parse_spawn_with(input: Value) -> Result<SpawnWith, RuntimeError> {
    let invalid = |what: &str| RuntimeError::InvalidArgument(what.to_string());
    let args: [Value; 4] = match input {
        Value::Tuple(args) => args.try_into().ok(),
        _ => None,
    }
    .ok_or_else(|| invalid("expected (manifest, init-state, wasm-bytes, options)"))?;
    let [manifest, init_state, wasm_bytes, options] = args;
    let Value::String(manifest) = manifest else {
        return Err(invalid("manifest must be a string"));
    };
    let Value::Option {
        value: init_state, ..
    } = init_state
    else {
        return Err(invalid("init-state must be option<value>"));
    };
    let Value::Record { fields, .. } = options else {
        return Err(invalid("options must be a spawn-options record"));
    };
    let (mut filter, mut wait) = (None, None);
    for (name, value) in fields {
        match (name.as_str(), value) {
            ("monitor", Value::Option { value: None, .. }) => {}
            ("monitor", Value::Option { value: Some(f), .. }) => {
                filter = Some(Pattern::try_from(*f).map_err(|e| {
                    RuntimeError::InvalidArgument(format!("options.monitor is no filter: {e}"))
                })?)
            }
            ("wait", Value::Bool(w)) => wait = Some(w),
            (name, _) => {
                return Err(RuntimeError::InvalidArgument(format!(
                    "options.{name}: unknown, or of the wrong type"
                )))
            }
        }
    }
    Ok(SpawnWith {
        manifest,
        init_state: init_state.map(|v| *v),
        wasm_bytes: parse_optional_bytes(&wasm_bytes),
        filter,
        wait: wait.ok_or_else(|| invalid("options.wait is missing"))?,
    })
}

/// Resolve + parse a manifest reference into a `ManifestConfig`, mapping failures
/// onto the `spawn-failure.bad-manifest` cause.
async fn load_manifest(manifest_path: &str) -> Result<ManifestConfig, Value> {
    let manifest_str = match resolve_reference(manifest_path).await {
        Ok(bytes) => String::from_utf8(bytes).map_err(|e| {
            Value::from(RuntimeError::SpawnFailed(SpawnFailure::BadManifest(
                format!("invalid manifest encoding: {}", e),
            )))
        })?,
        Err(e) => {
            return Err(Value::from(RuntimeError::SpawnFailed(
                SpawnFailure::BadManifest(format!("failed to load manifest: {}", e)),
            )))
        }
    };
    ManifestConfig::from_toml_str(&manifest_str).map_err(|e| {
        Value::from(RuntimeError::SpawnFailed(SpawnFailure::BadManifest(
            format!("failed to parse manifest: {}", e),
        )))
    })
}

/// Resolve the actor's wasm bytes: caller-provided, one of the host's built-in
/// packages (`package` equal to its name), cached fetch (static_package + a
/// wired cache), or a plain fetch. Failures map to `spawn-failure.wasm-fetch`.
/// Held to built-ins (`built_in_only`), only the second is allowed: anything
/// else is `permission-denied`.
async fn resolve_wasm(
    manifest: &ManifestConfig,
    provided: Option<Vec<u8>>,
    built_in: &[BuiltIn],
    cache: Option<&ResourceCache>,
    built_in_only: bool,
) -> Result<Vec<u8>, Value> {
    if built_in_only {
        if provided.is_some() {
            return Err(Value::from(RuntimeError::PermissionDenied(
                "spawning only built-in packages: no wasm bytes of the caller's".into(),
            )));
        }
        return match built_in.iter().find(|b| b.name == manifest.package) {
            Some(b) => Ok((*b.wasm).clone()),
            None => Err(Value::from(RuntimeError::PermissionDenied(format!(
                "spawning only built-in packages: {:?} isn't one",
                manifest.package
            )))),
        };
    }
    if let Some(bytes) = provided {
        return Ok(bytes);
    }
    if let Some(b) = built_in.iter().find(|b| b.name == manifest.package) {
        return Ok((*b.wasm).clone());
    }
    fn fetch_err(e: impl std::fmt::Display) -> Value {
        Value::from(RuntimeError::SpawnFailed(SpawnFailure::WasmFetch(format!(
            "failed to load WASM: {}",
            e
        ))))
    }
    match (manifest.static_package, cache) {
        (true, Some(cache)) => match resolve_reference_cached(&manifest.package, cache).await {
            Ok((arc, _hit)) => Ok((*arc).clone()),
            Err(e) => Err(fetch_err(e)),
        },
        _ => resolve_reference(&manifest.package)
            .await
            .map_err(fetch_err),
    }
}

/// Resolve init-state: explicit override wins; else fall back to
/// `manifest.initial_state`; else the conventional none sentinel.
fn resolve_init_state(override_state: Option<Value>, manifest: &ManifestConfig) -> Value {
    match override_state {
        Some(v) => v,
        None => match manifest.initial_state.as_ref() {
            Some(s) => Value::String(s.clone()),
            None => default_init_state(),
        },
    }
}

/// Convert Option<Vec<u8>> to a Pack Value matching option<list<u8>>
fn option_bytes_to_value(data: Option<Vec<u8>>) -> Value {
    match data {
        Some(bytes) => Value::Option {
            inner_type: ValueType::List(Box::new(ValueType::U8)),
            value: Some(Box::new(Value::List {
                elem_type: ValueType::U8,
                items: bytes.into_iter().map(Value::U8).collect(),
            })),
        },
        None => Value::Option {
            inner_type: ValueType::List(Box::new(ValueType::U8)),
            value: None,
        },
    }
}

/// Parse an optional byte list from a Pack Value
fn parse_optional_bytes(value: &Value) -> Option<Vec<u8>> {
    match value {
        Value::Option {
            value: Some(inner), ..
        } => {
            if let Value::Bytes(b) = inner.as_ref() {
                Some(b.clone())
            } else if let Value::List { items, .. } = inner.as_ref() {
                Some(
                    items
                        .iter()
                        .filter_map(|v| if let Value::U8(b) = v { Some(*b) } else { None })
                        .collect(),
                )
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Parse an optional u64 from a Pack Value
fn parse_optional_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Option {
            value: Some(inner), ..
        } => match inner.as_ref() {
            Value::U64(n) => Some(*n),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_runtime_interface_hash_determinism() {
        let a = runtime_interface();
        let b = runtime_interface();
        assert_eq!(a.hash(), b.hash());
        assert_eq!(a.name(), "theater:simple/runtime");
    }

    #[test]
    fn test_handler_name_and_exports() {
        let h = RuntimeHandler::new(RuntimeHostConfig {}, None);
        assert_eq!(h.name(), "runtime");
        assert_eq!(
            h.exports(),
            Some(vec!["theater:simple/runtime-handlers".to_string()])
        );
    }

    fn manifest(package: &str) -> ManifestConfig {
        ManifestConfig::from_toml_str(&format!(
            "name = \"t\"\nversion = \"0.1.0\"\npackage = {package:?}\n"
        ))
        .unwrap()
    }

    fn built_in(name: &str, wasm: &[u8]) -> BuiltIn {
        BuiltIn {
            name: name.to_string(),
            wasm: Arc::new(wasm.to_vec()),
        }
    }

    #[tokio::test]
    async fn a_built_in_name_wins_over_a_file_of_that_name() {
        let dir = std::env::temp_dir().join(format!("runtime-built-in-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("built-in");
        std::fs::write(&file, b"the file").unwrap();
        let path = file.to_string_lossy().to_string();
        let m = manifest(&path);
        // the control: unregistered, the name resolves to the file
        assert_eq!(
            resolve_wasm(&m, None, &[], None, false).await.unwrap(),
            b"the file"
        );
        // registered, the host's bytes win and the file is never read
        let b = built_in(&path, b"the host's");
        assert_eq!(
            resolve_wasm(&m, None, &[b], None, false).await.unwrap(),
            b"the host's"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn only_the_exact_name_is_built_in() {
        let b = built_in("built-in", b"the host's");
        assert_eq!(
            resolve_wasm(
                &manifest("built-in"),
                None,
                std::slice::from_ref(&b),
                None,
                false
            )
            .await
            .unwrap(),
            b"the host's"
        );
        for near in [
            "built-in ",
            "./built-in",
            "Built-in",
            "built-in.wasm",
            "store://built-in",
        ] {
            let got =
                resolve_wasm(&manifest(near), None, std::slice::from_ref(&b), None, false).await;
            assert!(
                got.map(|w| w != b"the host's").unwrap_or(true),
                "{near:?} matched"
            );
        }
    }

    #[test]
    fn a_child_handler_keeps_the_built_ins() {
        let h = RuntimeHandler::new(RuntimeHostConfig {}, None)
            .with_built_in("one", Arc::new(b"first".to_vec()))
            .with_built_in("two", Arc::new(b"second".to_vec()));
        let child = h.fresh();
        let got: Vec<(&str, &[u8])> = child
            .built_in
            .iter()
            .map(|b| (b.name.as_str(), b.wasm.as_slice()))
            .collect();
        assert_eq!(
            got,
            vec![("one", &b"first"[..]), ("two", &b"second"[..])],
            "fresh() keeps every built-in"
        );
        assert!(RuntimeHandler::new(RuntimeHostConfig {}, None)
            .built_in
            .is_empty());
    }

    #[test]
    fn a_name_given_again_replaces_its_bytes() {
        let h = RuntimeHandler::new(RuntimeHostConfig {}, None)
            .with_built_in("one", Arc::new(b"old".to_vec()))
            .with_built_in("two", Arc::new(b"second".to_vec()))
            .with_built_in("one", Arc::new(b"new".to_vec()));
        let mut got: Vec<(&str, &[u8])> = h
            .built_in
            .iter()
            .map(|b| (b.name.as_str(), b.wasm.as_slice()))
            .collect();
        got.sort();
        assert_eq!(got, vec![("one", &b"new"[..]), ("two", &b"second"[..])]);
    }

    #[tokio::test]
    async fn built_in_only_serves_built_ins_and_nothing_else() {
        let dir =
            std::env::temp_dir().join(format!("runtime-built-in-only-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a-file");
        std::fs::write(&file, b"the file").unwrap();
        let all = [built_in("one", b"first")];
        let denied = |r: Result<Vec<u8>, Value>| {
            let e = format!("{:?}", r.expect_err("refused"));
            assert!(
                e.contains("permission-denied") || e.contains("PermissionDenied"),
                "{e}"
            );
        };
        assert_eq!(
            resolve_wasm(&manifest("one"), None, &all, None, true)
                .await
                .unwrap(),
            b"first"
        );
        // the caller's own bytes, even naming a built-in
        denied(resolve_wasm(&manifest("one"), Some(b"mine".to_vec()), &all, None, true).await);
        // a file that exists
        denied(resolve_wasm(&manifest(&file.to_string_lossy()), None, &all, None, true).await);
        // the control: not held to built-ins, both are served
        assert_eq!(
            resolve_wasm(&manifest("one"), Some(b"mine".to_vec()), &all, None, false)
                .await
                .unwrap(),
            b"mine"
        );
        assert_eq!(
            resolve_wasm(&manifest(&file.to_string_lossy()), None, &all, None, false)
                .await
                .unwrap(),
            b"the file"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn each_built_in_serves_its_own_name() {
        let all = [built_in("one", b"first"), built_in("two", b"second")];
        assert_eq!(
            resolve_wasm(&manifest("one"), None, &all, None, false)
                .await
                .unwrap(),
            b"first"
        );
        assert_eq!(
            resolve_wasm(&manifest("two"), None, &all, None, false)
                .await
                .unwrap(),
            b"second"
        );
    }

    #[test]
    fn test_require_gate() {
        assert!(require(&None, false).is_err());
        assert!(require(&None, true).is_err());
        let ro = Some(RuntimePermissions {
            inspect: true,
            mutate: false,
            children: false,
            built_in_only: false,
        });
        assert!(require(&ro, false).is_ok());
        assert!(require(&ro, true).is_err());
        let rw = Some(RuntimePermissions {
            inspect: true,
            mutate: true,
            children: false,
            built_in_only: false,
        });
        assert!(require(&rw, false).is_ok());
        assert!(require(&rw, true).is_ok());
    }

    /// A fake runtime for the host functions: `live` actors, a fresh id per
    /// spawn, stop and kill remove, shutdown is counted. Returns the command
    /// sender, the live list and the shutdown count.
    type FakeRuntime = (
        mpsc::UnboundedSender<TheaterCommand>,
        Arc<Mutex<Vec<TheaterId>>>,
        Arc<Mutex<u32>>,
    );

    fn fake_runtime(live: Vec<TheaterId>) -> FakeRuntime {
        let (tx, mut rx) = mpsc::unbounded_channel::<TheaterCommand>();
        let live = Arc::new(Mutex::new(live));
        let shutdowns = Arc::new(Mutex::new(0));
        let (l, n) = (live.clone(), shutdowns.clone());
        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    TheaterCommand::SpawnActor { response_tx, .. } => {
                        let id = TheaterId::generate();
                        l.lock().unwrap().push(id);
                        let _ = response_tx.send(Ok(id));
                    }
                    TheaterCommand::GetActors { response_tx } => {
                        let rows = l
                            .lock()
                            .unwrap()
                            .iter()
                            .map(|id| (*id, "a".to_string(), None))
                            .collect();
                        let _ = response_tx.send(Ok(rows));
                    }
                    TheaterCommand::StopActor {
                        actor_id,
                        response_tx,
                    }
                    | TheaterCommand::TerminateActor {
                        actor_id,
                        response_tx,
                    } => {
                        l.lock().unwrap().retain(|id| *id != actor_id);
                        let _ = response_tx.send(Ok(()));
                    }
                    TheaterCommand::ShutdownRuntime => *n.lock().unwrap() += 1,
                    _ => {}
                }
            }
        });
        (tx, live, shutdowns)
    }

    /// Register a runtime handler with `perms` for actor `me`, and return its
    /// host functions by name.
    fn host_fns(
        perms: RuntimePermissions,
        me: TheaterId,
        theater_tx: mpsc::UnboundedSender<TheaterCommand>,
    ) -> std::collections::HashMap<String, theater::pack_bridge::HostFn> {
        let mut h = RuntimeHandler::new(RuntimeHostConfig {}, Some(perms)).fresh();
        let mut imports = theater::pack_bridge::HostImports::new();
        let mut ctx = HandlerContext::new();
        ctx.actor_id = Some(me);
        ctx.theater_tx = Some(theater_tx);
        h.register_host_functions(&mut imports, &mut ctx).unwrap();
        imports
            .imports()
            .iter()
            .map(|i| (i.function.clone(), i.func.clone()))
            .collect()
    }

    /// The runtime-error case name of an err answer, or "ok".
    async fn call(
        fns: &std::collections::HashMap<String, theater::pack_bridge::HostFn>,
        name: &str,
        input: Value,
    ) -> (String, Value) {
        match (fns[name])(input).await.expect("host fn") {
            Value::Result { value: Ok(v), .. } => ("ok".to_string(), *v),
            Value::Result { value: Err(e), .. } => match *e {
                Value::Variant {
                    case_name, payload, ..
                } => (
                    case_name,
                    payload.into_iter().next().unwrap_or(Value::Tuple(vec![])),
                ),
                other => ("err".to_string(), other),
            },
            other => panic!("not a result: {other:?}"),
        }
    }

    fn spawn_args(manifest: &str) -> Value {
        Value::Tuple(vec![
            Value::String(manifest.to_string()),
            Value::Option {
                inner_type: ValueType::String,
                value: None,
            },
            Value::Option {
                inner_type: ValueType::List(Box::new(ValueType::U8)),
                value: Some(Box::new(Value::Bytes(b"wasm".to_vec()))),
            },
        ])
    }

    /// 0284: with only `children`, an actor spawns, inspects, stops and kills
    /// its own children, and is refused for any other actor and for
    /// shutdown-runtime.
    #[tokio::test]
    async fn a_children_grant_covers_only_the_actors_it_spawned() {
        let dir = std::env::temp_dir().join(format!("runtime-children-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = dir.join("child.toml");
        std::fs::write(
            &manifest,
            "name = \"child\"\nversion = \"0.1.0\"\npackage = \"x.wasm\"\n",
        )
        .unwrap();
        let manifest = manifest.to_string_lossy().to_string();

        let (me, sibling) = (TheaterId::generate(), TheaterId::generate());
        let (tx, live, shutdowns) = fake_runtime(vec![me, sibling]);
        let perms = RuntimePermissions {
            children: true,
            ..Default::default()
        };
        let fns = host_fns(perms, me, tx);

        // spawn two children
        let (r, a) = call(&fns, "spawn", spawn_args(&manifest)).await;
        assert_eq!(r, "ok", "{a:?}");
        let (r, b) = call(&fns, "spawn", spawn_args(&manifest)).await;
        assert_eq!(r, "ok", "{b:?}");
        let (a, b) = (a, b);

        // list-actors shows only its own
        let (r, list) = call(&fns, "list-actors", Value::Tuple(vec![])).await;
        assert_eq!(r, "ok");
        let Value::List { items, .. } = list else {
            panic!()
        };
        assert_eq!(items.len(), 2, "{items:?}");

        // stop one child, kill the other
        assert_eq!(call(&fns, "stop-actor", a.clone()).await.0, "ok");
        assert_eq!(call(&fns, "kill-actor", b.clone()).await.0, "ok");
        assert_eq!(*live.lock().unwrap(), vec![me, sibling]);

        // a stopped child has left the set: refused, as any non-child
        let (r, why) = call(&fns, "stop-actor", a).await;
        assert_eq!(r, "permission-denied", "{why:?}");
        // a sibling and itself: refused, and they keep running
        for other in [sibling, me] {
            let target = Value::String(other.to_string());
            for f in [
                "stop-actor",
                "kill-actor",
                "get-actor-status",
                "get-actor-state",
                "get-actor-manifest",
                "get-actor-grants",
            ] {
                let (r, why) = call(&fns, f, target.clone()).await;
                assert_eq!(r, "permission-denied", "{f} {other}: {why:?}");
            }
        }
        assert_eq!(*live.lock().unwrap(), vec![me, sibling]);
        // never shutdown-runtime, nor the spawn subscriptions
        assert_eq!(
            call(&fns, "shutdown-runtime", Value::Tuple(vec![])).await.0,
            "permission-denied"
        );
        assert_eq!(
            call(&fns, "subscribe-to-spawns", Value::Tuple(vec![]))
                .await
                .0,
            "permission-denied"
        );
        assert_eq!(*shutdowns.lock().unwrap(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 0284: a child that exits on its own leaves the set: list-actors drops it,
    /// and a call on it is refused like any other non-child.
    #[tokio::test]
    async fn a_child_that_exits_leaves_the_set() {
        let dir =
            std::env::temp_dir().join(format!("runtime-children-exit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = dir.join("child.toml");
        std::fs::write(
            &manifest,
            "name = \"child\"\nversion = \"0.1.0\"\npackage = \"x.wasm\"\n",
        )
        .unwrap();
        let manifest = manifest.to_string_lossy().to_string();

        let me = TheaterId::generate();
        let (tx, live, _) = fake_runtime(vec![me]);
        let fns = host_fns(
            RuntimePermissions {
                children: true,
                ..Default::default()
            },
            me,
            tx,
        );
        let (_, a) = call(&fns, "spawn", spawn_args(&manifest)).await;
        let (_, b) = call(&fns, "spawn", spawn_args(&manifest)).await;
        let Value::String(a_id) = &a else { panic!() };
        let Value::String(b_id) = &b else { panic!() };
        // both exit by themselves
        live.lock()
            .unwrap()
            .retain(|id| id.to_string() != *a_id && id.to_string() != *b_id);

        // a call finds a gone: not-found the first time, then it is no child
        assert_eq!(
            call(&fns, "stop-actor", a.clone()).await.0,
            "actor-not-found"
        );
        assert_eq!(call(&fns, "stop-actor", a).await.0, "permission-denied");
        // list-actors drops b, and then b is no child either
        let (_, list) = call(&fns, "list-actors", Value::Tuple(vec![])).await;
        let Value::List { items, .. } = list else {
            panic!()
        };
        assert!(items.is_empty(), "{items:?}");
        assert_eq!(
            call(&fns, "get-actor-status", b).await.0,
            "permission-denied"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Children are per actor: another actor's handler starts with none, so a
    /// sibling's child is not its child.
    #[tokio::test]
    async fn each_actor_has_its_own_children() {
        let dir = std::env::temp_dir().join(format!("runtime-children-own-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = dir.join("child.toml");
        std::fs::write(
            &manifest,
            "name = \"child\"\nversion = \"0.1.0\"\npackage = \"x.wasm\"\n",
        )
        .unwrap();
        let manifest = manifest.to_string_lossy().to_string();

        let (one, two) = (TheaterId::generate(), TheaterId::generate());
        let (tx, live, _) = fake_runtime(vec![one, two]);
        let perms = RuntimePermissions {
            children: true,
            ..Default::default()
        };
        let template = RuntimeHandler::new(RuntimeHostConfig {}, Some(perms.clone()));
        let fns_for = |me: TheaterId| {
            let mut h = template.fresh();
            let mut imports = theater::pack_bridge::HostImports::new();
            let mut ctx = HandlerContext::new();
            ctx.actor_id = Some(me);
            ctx.theater_tx = Some(tx.clone());
            h.register_host_functions(&mut imports, &mut ctx).unwrap();
            imports
                .imports()
                .iter()
                .map(|i| (i.function.clone(), i.func.clone()))
                .collect::<std::collections::HashMap<_, _>>()
        };
        let (f1, f2) = (fns_for(one), fns_for(two));
        let (_, child) = call(&f1, "spawn", spawn_args(&manifest)).await;
        assert_eq!(
            call(&f2, "stop-actor", child.clone()).await.0,
            "permission-denied"
        );
        assert_eq!(live.lock().unwrap().len(), 3);
        assert_eq!(call(&f1, "stop-actor", child).await.0, "ok");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// mutate and inspect are unchanged: they cover every actor.
    #[test]
    fn mutate_and_inspect_cover_any_actor() {
        let none = Children::default();
        let any = TheaterId::generate();
        let rw = Some(RuntimePermissions {
            inspect: true,
            mutate: true,
            ..Default::default()
        });
        assert!(require_target(&rw, true, &none, any).is_ok());
        assert!(require_target(&rw, false, &none, any).is_ok());
        assert!(require_spawn(&rw).is_ok());
        let ro = Some(RuntimePermissions {
            inspect: true,
            ..Default::default()
        });
        assert!(require_target(&ro, false, &none, any).is_ok());
        assert!(require_target(&ro, true, &none, any).is_err());
        assert!(require_spawn(&ro).is_err());
        assert!(require_spawn(&None).is_err());
    }
}
