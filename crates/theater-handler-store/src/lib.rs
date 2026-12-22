//! # Store Handler
//!
//! Provides content storage capabilities to WebAssembly actors in the Theater system.
//! This handler allows actors to store, retrieve, and manage content with labels in a
//! content-addressed storage system.
//!
//! ## Features
//!
//! - Content-addressed storage; refs name their hash (`sha256:<hex>`, or SHA-1 for older stores)
//! - Label-based content management
//! - Store, retrieve, list, and delete operations
//! - Permission-based access control
//! - Complete event chain recording for auditability
//!
//! ## Usage
//!
//! ```rust
//! use theater_handler_store::{StoreHandler, StoreHandlerConfig};
//!
//! let config = StoreHandlerConfig::default();
//! let handler = StoreHandler::new(config, None);
//! ```

pub mod events;

use std::future::Future;
use std::pin::Pin;
use std::time::Instant;
use thiserror::Error;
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
            "store phase complete",
        );
    }
}

use serde::{Deserialize, Serialize};
use theater::actor::handle::ActorHandle;
use theater::actor::types::ActorError;
use theater::config::permissions::{HandlerPermission, StorePermissions};
use theater::handler::{Handler, HandlerContext, SharedActorInstance};
use theater::shutdown::ShutdownReceiver;
use theater_store::{
    check_content_ref, check_label, check_store_id, ContentRef, ContentStore, Label,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct StoreHandlerConfig {
    /// Custom base path for the content store. If not set, uses the default location.
    #[serde(default)]
    pub base_path: Option<std::path::PathBuf>,
    /// Fixed store ID. If set, actors will use this ID instead of creating a new store.
    /// This allows multiple actors to share the same store.
    #[serde(default)]
    pub store_id: Option<String>,
}

// Pack integration
use theater::pack_bridge::{
    pact_result_host_fn, parse_pact, plain_host_fn, InterfaceImpl, TypeHash, Value,
};

// ============================================================================
// Interface Declarations
// ============================================================================

/// Embedded store.pact file content
const STORE_PACT: &str = include_str!("../store.pact");

/// Declare the theater:simple/store interface from the pact file.
/// Content-refs are represented as strings (hash values) for simplicity.
///
/// Functions for content-addressed storage:
/// - new() -> result<string, string>                                           (returns store-id)
/// - store(store-id, content: list<u8>) -> result<string, string>              (returns content-ref hash)
/// - get(store-id, content-ref: string) -> result<list<u8>, string>            (content-ref is hash string)
/// - exists(store-id, content-ref: string) -> result<bool, string>
/// - label(store-id, label, content-ref: string) -> result<_, string>
/// - get-by-label(store-id, label) -> result<option<string>, string>           (returns option<content-ref hash>)
/// - remove-label(store-id, label) -> result<_, string>
/// - store-at-label(store-id, label, content: list<u8>) -> result<string, string>
/// - replace-content-at-label(store-id, label, content: list<u8>) -> result<string, string>
/// - replace-at-label(store-id, label, content-ref: string) -> result<_, string>
/// - list-all-content(store-id) -> result<list<string>, string>                (list of content-ref hashes)
/// - calculate-total-size(store-id) -> result<u64, string>
/// - list-labels(store-id) -> result<list<string>, string>
fn store_interface() -> InterfaceImpl {
    let pact = parse_pact(STORE_PACT).expect("embedded store.pact should be valid");
    InterfaceImpl::from_pact(&pact)
}

/// Errors that can occur during store operations
#[derive(Error, Debug)]
pub enum StoreError {
    #[error("Store error: {0}")]
    StoreError(String),

    #[error("Actor error: {0}")]
    ActorError(#[from] ActorError),

    #[error("Serialization error: {0}")]
    SerializationError(#[from] serde_json::Error),
}

/// Handler for providing content storage access to WebAssembly actors
#[derive(Clone)]
pub struct StoreHandler {
    permissions: Option<StorePermissions>,
    /// Custom base path for content storage. If None, uses the default theater home location.
    base_path: Option<std::path::PathBuf>,
    /// Fixed store ID. If set, the `new()` function returns this ID instead of creating a new store.
    store_id: Option<String>,
}

impl StoreHandler {
    /// Create a new store handler with the given configuration and permissions
    pub fn new(config: StoreHandlerConfig, permissions: Option<StorePermissions>) -> Self {
        Self {
            permissions,
            base_path: config.base_path,
            store_id: config.store_id,
        }
    }

    /// Get the interface declarations for this handler.
    pub fn interfaces(&self) -> Vec<InterfaceImpl> {
        vec![store_interface()]
    }
}

// Helper functions for parsing Composite Value inputs

fn parse_content_ref(value: &Value) -> Result<ContentRef, Value> {
    match value {
        Value::String(hash) => {
            check_content_ref(hash).map_err(|e| Value::String(e.to_string()))?;
            Ok(ContentRef::new(hash.clone()))
        }
        _ => Err(Value::String("Expected string for content-ref".to_string())),
    }
}

/// A label from an actor: a relative path of plain segments, never one that leaves `labels/`
fn parse_label(name: String) -> Result<Label, Value> {
    check_label(&name).map_err(|e| Value::String(e.to_string()))?;
    Ok(Label::new(name))
}

fn parse_store_id(input: &Value) -> Result<String, Value> {
    match input {
        Value::String(s) => Ok(s.clone()),
        Value::Tuple(fields) if fields.len() == 1 => match &fields[0] {
            Value::String(s) => Ok(s.clone()),
            _ => Err(Value::String("Expected string for store_id".to_string())),
        },
        _ => Err(Value::String("Expected string for store_id".to_string())),
    }
}

fn parse_store_id_and_ref(input: &Value) -> Result<(String, ContentRef), Value> {
    match input {
        Value::Tuple(fields) if fields.len() == 2 => {
            let store_id = match &fields[0] {
                Value::String(s) => s.clone(),
                _ => return Err(Value::String("Expected string for store_id".to_string())),
            };
            let content_ref = parse_content_ref(&fields[1])?;
            Ok((store_id, content_ref))
        }
        _ => Err(Value::String(
            "Expected tuple (store_id, content_ref)".to_string(),
        )),
    }
}

fn parse_store_id_and_label(input: &Value) -> Result<(String, String), Value> {
    match input {
        Value::Tuple(fields) if fields.len() == 2 => {
            let store_id = match &fields[0] {
                Value::String(s) => s.clone(),
                _ => return Err(Value::String("Expected string for store_id".to_string())),
            };
            let label = match &fields[1] {
                Value::String(s) => s.clone(),
                _ => return Err(Value::String("Expected string for label".to_string())),
            };
            Ok((store_id, label))
        }
        _ => Err(Value::String(
            "Expected tuple (store_id, label)".to_string(),
        )),
    }
}

fn parse_store_label_ref(input: &Value) -> Result<(String, String, ContentRef), Value> {
    match input {
        Value::Tuple(fields) if fields.len() == 3 => {
            let store_id = match &fields[0] {
                Value::String(s) => s.clone(),
                _ => return Err(Value::String("Expected string for store_id".to_string())),
            };
            let label = match &fields[1] {
                Value::String(s) => s.clone(),
                _ => return Err(Value::String("Expected string for label".to_string())),
            };
            let content_ref = parse_content_ref(&fields[2])?;
            Ok((store_id, label, content_ref))
        }
        _ => Err(Value::String(
            "Expected tuple (store_id, label, content_ref)".to_string(),
        )),
    }
}

fn parse_store_label_content(input: &Value) -> Result<(String, String, Vec<u8>), Value> {
    match input {
        Value::Tuple(fields) if fields.len() == 3 => {
            let store_id = match &fields[0] {
                Value::String(s) => s.clone(),
                _ => return Err(Value::String("Expected string for store_id".to_string())),
            };
            let label = match &fields[1] {
                Value::String(s) => s.clone(),
                _ => return Err(Value::String("Expected string for label".to_string())),
            };
            let content = match &fields[2] {
                Value::Bytes(b) => b.clone(),
                Value::List { items, .. } => items
                    .iter()
                    .filter_map(|v| match v {
                        Value::U8(b) => Some(*b),
                        _ => None,
                    })
                    .collect::<Vec<u8>>(),
                _ => return Err(Value::String("Expected list<u8> for content".to_string())),
            };
            Ok((store_id, label, content))
        }
        _ => Err(Value::String(
            "Expected tuple (store_id, label, content)".to_string(),
        )),
    }
}

impl Handler for StoreHandler {
    fn create_instance(
        &self,
        config: Option<&theater::config::actor_manifest::HandlerConfig>,
    ) -> Box<dyn Handler> {
        use crate::StoreHandlerConfig;

        match config {
            Some(c) => {
                let store_config = c.parse::<StoreHandlerConfig>().unwrap_or_else(|e| {
                    tracing::warn!("invalid store handler config: {}; using default", e);
                    StoreHandlerConfig::default()
                });
                Box::new(StoreHandler::new(store_config, self.permissions.clone()))
            }
            None => Box::new(self.clone()),
        }
    }

    fn set_permissions(&mut self, permissions: Option<&HandlerPermission>) {
        self.permissions = permissions.and_then(|p| p.store.clone());
    }

    fn setup(
        &mut self,
        _actor_handle: ActorHandle,
        _actor_instance: SharedActorInstance,
        shutdown_receiver: ShutdownReceiver,
        _event_rx: theater::handler::HandlerEventReceiver,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> {
        info!("Store handler setup");

        Box::pin(async move {
            shutdown_receiver.wait_for_shutdown().await;
            info!("Store handler received shutdown signal");
            Ok(())
        })
    }

    fn check_child_config(
        &self,
        config: &theater::config::actor_manifest::HandlerConfig,
    ) -> Result<(), String> {
        let child = config
            .parse::<StoreHandlerConfig>()
            .map_err(|e| format!("invalid config: {}", e))?;
        // Unset means the default store under the theater home, which is
        // outside a spawner that was given its own base_path.
        match (&self.base_path, &child.base_path) {
            (None, None) => Ok(()),
            (Some(root), Some(path)) => {
                theater::config::enforcement::check_path_within("base_path", path, root)
            }
            (Some(root), None) => Err(format!(
                "base_path is unset (the default store) but the spawner's is {:?}",
                root
            )),
            (None, Some(path)) => Err(format!(
                "base_path {:?} is not allowed: the spawner uses the default store",
                path
            )),
        }
    }

    fn name(&self) -> &str {
        "store"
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
        None
    }

    fn interface_hashes(&self) -> Vec<(String, TypeHash)> {
        self.interfaces()
            .iter()
            .map(|i| (i.name().to_string(), i.hash()))
            .collect()
    }

    fn interfaces(&self) -> Vec<theater::pack_bridge::InterfaceImpl> {
        vec![store_interface()]
    }

    // =========================================================================
    // Composite Integration
    // =========================================================================

    fn register_host_functions(
        &mut self,
        imports: &mut theater::pack_bridge::HostImports,
        ctx: &mut HandlerContext,
    ) -> anyhow::Result<()> {
        info!("Setting up store host functions (Pack)");

        // Check if already satisfied
        if ctx.is_satisfied("theater:simple/store") {
            info!("theater:simple/store already satisfied, skipping");
            return Ok(());
        }

        if self.permissions.is_none() {
            theater::pack_bridge::define_refused(
                imports,
                &store_interface(),
                "permission denied: store capability not granted (permission_policy.store)",
            );
            ctx.mark_satisfied("theater:simple/store");
            return Ok(());
        }

        // Clone base_path and store_id for use in each closure
        let bp_new = self.base_path.clone();
        let configured_store_id = self.store_id.clone();
        // where an actor's stores live, and the one store its manifest fixes, if any (make_store)
        let scope = (self.base_path.clone(), self.store_id.clone());
        let bp_store = scope.clone();
        let bp_get = scope.clone();
        let bp_exists = scope.clone();
        let bp_label = scope.clone();
        let bp_get_by_label = scope.clone();
        let bp_remove_label = scope.clone();
        let bp_store_at_label = scope.clone();
        let bp_replace_content = scope.clone();
        let bp_replace_at = scope.clone();
        let bp_list_all = scope.clone();
        let bp_calc_size = scope.clone();
        let bp_list_labels = scope.clone();

        // The store an actor names: its id must be one plain name (an id is a directory, and an
        // absolute or `..` id would put the store anywhere), and, when the manifest fixes the store
        // (`store_id`), that one: an actor reaches no other store, its siblings' included.
        fn make_store(
            store_id: &str,
            scope: &(Option<std::path::PathBuf>, Option<String>),
        ) -> Result<ContentStore, Value> {
            let (base_path, configured) = scope;
            check_store_id(store_id).map_err(|e| Value::String(e.to_string()))?;
            if let Some(ref id) = configured {
                if store_id != id {
                    return Err(Value::String(format!(
                        "store {:?} isn't this actor's: its manifest names store {:?}",
                        store_id, id
                    )));
                }
            }
            Ok(if let Some(ref bp) = base_path {
                ContentStore::from_id_with_base_path(store_id, bp.clone())
            } else {
                ContentStore::from_id(store_id)
            })
        }

        // new() -> result<string, string>
        imports.define(
            "theater:simple/store",
            "new",
            plain_host_fn(move |_input: Value| {
                let configured_store_id = configured_store_id.clone();
                let bp_new = bp_new.clone();
                async move {
                    let _ph = PhaseLog::new("store.new");
                    use theater::ValueType;
                    // If a store_id is configured, use it; otherwise create a new store
                    let store_id = if let Some(ref id) = configured_store_id {
                        // Use the configured store ID - just return it without creating new store
                        id.clone()
                    } else {
                        // Create a new store with a new UUID
                        let store = if let Some(ref bp) = bp_new {
                            ContentStore::new_with_base_path(bp.clone())
                        } else {
                            ContentStore::new()
                        };
                        store.id().to_string()
                    };
                    // Return Ok(store_id) as Result
                    Value::Result {
                        ok_type: ValueType::String,
                        err_type: ValueType::String,
                        value: Ok(Box::new(Value::String(store_id))),
                    }
                }
            }),
        );
        // store(store-id: string, content: list<u8>) -> result<string, string>
        imports.define(
            "theater:simple/store",
            "store",
            pact_result_host_fn(move |input: Value| {
                let bp = bp_store.clone();
                async move {
                    let _ph = PhaseLog::new("store.store");
                    // Parse input tuple: (store_id, content)
                    let (store_id, content) = match input {
                        Value::Tuple(fields) if fields.len() == 2 => {
                            let store_id = match &fields[0] {
                                Value::String(s) => s.clone(),
                                _ => {
                                    return Err(Value::String(
                                        "Expected string for store_id".to_string(),
                                    ))
                                }
                            };
                            let content = match &fields[1] {
                                Value::Bytes(b) => b.clone(),
                                Value::List { items, .. } => items
                                    .iter()
                                    .filter_map(|v| match v {
                                        Value::U8(b) => Some(*b),
                                        _ => None,
                                    })
                                    .collect::<Vec<u8>>(),
                                _ => {
                                    return Err(Value::String(
                                        "Expected list<u8> for content".to_string(),
                                    ))
                                }
                            };
                            (store_id, content)
                        }
                        _ => {
                            return Err(Value::String(
                                "Expected tuple (store_id, content)".to_string(),
                            ))
                        }
                    };

                    let store = make_store(&store_id, &bp)?;
                    let content_ref = store.store(content).await;
                    debug!("Content stored successfully: {}", content_ref.hash());

                    // Return content-ref as string (the hash)
                    Ok(Value::String(content_ref.hash().to_string()))
                }
            }),
        );
        // get(store-id: string, content-ref: content-ref) -> result<list<u8>, string>
        imports.define(
            "theater:simple/store",
            "get",
            pact_result_host_fn(move |input: Value| {
                let bp = bp_get.clone();
                async move {
                    let _ph = PhaseLog::new("store.get");
                    let (store_id, content_ref) = parse_store_id_and_ref(&input)?;
                    let store = make_store(&store_id, &bp)?;

                    match store.get(&content_ref).await {
                        Ok(content) => {
                            use theater::ValueType;
                            debug!("Content retrieved successfully");
                            Ok(Value::List {
                                elem_type: ValueType::U8,
                                items: content.into_iter().map(Value::U8).collect(),
                            })
                        }
                        Err(e) => {
                            error!("Error retrieving content: {}", e);
                            Err(Value::String(e.to_string()))
                        }
                    }
                }
            }),
        );
        // exists(store-id: string, content-ref: content-ref) -> result<bool, string>
        imports.define(
            "theater:simple/store",
            "exists",
            pact_result_host_fn(move |input: Value| {
                let bp = bp_exists.clone();
                async move {
                    let _ph = PhaseLog::new("store.exists");
                    let (store_id, content_ref) = parse_store_id_and_ref(&input)?;
                    let store = make_store(&store_id, &bp)?;

                    let exists = store.exists(&content_ref).await;
                    debug!("Content existence checked successfully");
                    Ok::<Value, Value>(Value::Bool(exists))
                }
            }),
        );
        // label(store-id: string, label: string, content-ref: content-ref) -> result<_, string>
        imports.define(
            "theater:simple/store",
            "label",
            pact_result_host_fn(move |input: Value| {
                let bp = bp_label.clone();
                async move {
                    let _ph = PhaseLog::new("store.label");
                    let (store_id, label_string, content_ref) = parse_store_label_ref(&input)?;
                    let store = make_store(&store_id, &bp)?;
                    let label = parse_label(label_string)?;

                    match store.label(&label, &content_ref).await {
                        Ok(_) => {
                            debug!("Content labeled successfully");
                            Ok(Value::Tuple(vec![]))
                        }
                        Err(e) => {
                            error!("Error labeling content: {}", e);
                            Err(Value::String(e.to_string()))
                        }
                    }
                }
            }),
        );
        // get-by-label(store-id: string, label: string) -> result<option<string>, string>
        imports.define(
            "theater:simple/store",
            "get-by-label",
            pact_result_host_fn(move |input: Value| {
                let bp = bp_get_by_label.clone();
                async move {
                    let _ph = PhaseLog::new("store.get_by_label");
                    let (store_id, label_string) = parse_store_id_and_label(&input)?;
                    let store = make_store(&store_id, &bp)?;
                    let label = parse_label(label_string)?;

                    match store.get_by_label(&label).await {
                        Ok(content_ref_opt) => {
                            use theater::ValueType;
                            debug!("Content reference by label retrieved successfully");
                            match content_ref_opt {
                                Some(cr) => Ok(Value::Option {
                                    inner_type: ValueType::String,
                                    value: Some(Box::new(Value::String(cr.hash().to_string()))),
                                }),
                                None => Ok(Value::Option {
                                    inner_type: ValueType::String,
                                    value: None,
                                }),
                            }
                        }
                        Err(e) => {
                            error!("Error retrieving content by label: {}", e);
                            Err(Value::String(e.to_string()))
                        }
                    }
                }
            }),
        );
        // remove-label(store-id: string, label: string) -> result<_, string>
        imports.define(
            "theater:simple/store",
            "remove-label",
            pact_result_host_fn(move |input: Value| {
                let bp = bp_remove_label.clone();
                async move {
                    let _ph = PhaseLog::new("store.remove_label");
                    let (store_id, label_string) = parse_store_id_and_label(&input)?;
                    let store = make_store(&store_id, &bp)?;
                    let label = parse_label(label_string)?;

                    match store.remove_label(&label).await {
                        Ok(_) => {
                            debug!("Label removed successfully");
                            Ok(Value::Tuple(vec![]))
                        }
                        Err(e) => {
                            error!("Error removing label: {}", e);
                            Err(Value::String(e.to_string()))
                        }
                    }
                }
            }),
        );
        // store-at-label(store-id: string, label: string, content: list<u8>) -> result<string, string>
        imports.define(
            "theater:simple/store",
            "store-at-label",
            pact_result_host_fn(move |input: Value| {
                let bp = bp_store_at_label.clone();
                async move {
                    let _ph = PhaseLog::new("store.store_at_label");
                    let (store_id, label_string, content) = parse_store_label_content(&input)?;
                    let store = make_store(&store_id, &bp)?;
                    let label = parse_label(label_string)?;

                    match store.store_at_label(&label, content).await {
                        Ok(content_ref) => {
                            debug!("Content stored at label successfully");
                            Ok(Value::String(content_ref.hash().to_string()))
                        }
                        Err(e) => {
                            error!("Error storing content at label: {}", e);
                            Err(Value::String(e.to_string()))
                        }
                    }
                }
            }),
        );
        // replace-content-at-label(store-id: string, label: string, content: list<u8>) -> result<string, string>
        imports.define(
            "theater:simple/store",
            "replace-content-at-label",
            pact_result_host_fn(move |input: Value| {
                let bp = bp_replace_content.clone();
                async move {
                    let _ph = PhaseLog::new("store.replace_content_at_label");
                    let (store_id, label_string, content) = parse_store_label_content(&input)?;
                    let store = make_store(&store_id, &bp)?;
                    let label = parse_label(label_string)?;

                    match store.replace_content_at_label(&label, content).await {
                        Ok(content_ref) => {
                            debug!("Content at label replaced successfully");
                            Ok(Value::String(content_ref.hash().to_string()))
                        }
                        Err(e) => {
                            error!("Error replacing content at label: {}", e);
                            Err(Value::String(e.to_string()))
                        }
                    }
                }
            }),
        );
        // replace-at-label(store-id: string, label: string, content-ref: content-ref) -> result<_, string>
        imports.define(
            "theater:simple/store",
            "replace-at-label",
            pact_result_host_fn(move |input: Value| {
                let bp = bp_replace_at.clone();
                async move {
                    let _ph = PhaseLog::new("store.replace_at_label");
                    let (store_id, label_string, content_ref) = parse_store_label_ref(&input)?;
                    let store = make_store(&store_id, &bp)?;
                    let label = parse_label(label_string)?;

                    match store.replace_at_label(&label, &content_ref).await {
                        Ok(_) => {
                            debug!("Content at label replaced with reference successfully");
                            Ok(Value::Tuple(vec![]))
                        }
                        Err(e) => {
                            error!("Error replacing content at label: {}", e);
                            Err(Value::String(e.to_string()))
                        }
                    }
                }
            }),
        );
        // list-all-content(store-id: string) -> result<list<string>, string>
        imports.define(
            "theater:simple/store",
            "list-all-content",
            pact_result_host_fn(move |input: Value| {
                let bp = bp_list_all.clone();
                async move {
                    let _ph = PhaseLog::new("store.list_all_content");
                    let store_id = parse_store_id(&input)?;
                    let store = make_store(&store_id, &bp)?;

                    match store.list_all_content().await {
                        Ok(content_refs) => {
                            use theater::ValueType;
                            debug!("All content references listed successfully");
                            let refs: Vec<Value> = content_refs
                                .into_iter()
                                .map(|cr| Value::String(cr.hash().to_string()))
                                .collect();
                            Ok(Value::List {
                                elem_type: ValueType::String,
                                items: refs,
                            })
                        }
                        Err(e) => {
                            error!("Error listing all content: {}", e);
                            Err(Value::String(e.to_string()))
                        }
                    }
                }
            }),
        );
        // calculate-total-size(store-id: string) -> result<u64, string>
        imports.define(
            "theater:simple/store",
            "calculate-total-size",
            pact_result_host_fn(move |input: Value| {
                let bp = bp_calc_size.clone();
                async move {
                    let _ph = PhaseLog::new("store.calculate_total_size");
                    let store_id = parse_store_id(&input)?;
                    let store = make_store(&store_id, &bp)?;

                    match store.calculate_total_size().await {
                        Ok(total_size) => {
                            debug!("Total size calculated successfully");
                            Ok(Value::U64(total_size))
                        }
                        Err(e) => {
                            error!("Error calculating total size: {}", e);
                            Err(Value::String(e.to_string()))
                        }
                    }
                }
            }),
        );
        // list-labels(store-id: string) -> result<list<string>, string>
        imports.define(
            "theater:simple/store",
            "list-labels",
            pact_result_host_fn(move |input: Value| {
                let bp = bp_list_labels.clone();
                async move {
                    let _ph = PhaseLog::new("store.list_labels");
                    let store_id = parse_store_id(&input)?;
                    let store = make_store(&store_id, &bp)?;

                    match store.list_labels().await {
                        Ok(labels) => {
                            use theater::ValueType;
                            debug!("Labels listed successfully");
                            let label_values: Vec<Value> =
                                labels.into_iter().map(Value::String).collect();
                            Ok(Value::List {
                                elem_type: ValueType::String,
                                items: label_values,
                            })
                        }
                        Err(e) => {
                            error!("Error listing labels: {}", e);
                            Err(Value::String(e.to_string()))
                        }
                    }
                }
            }),
        );

        ctx.mark_satisfied("theater:simple/store");
        info!("Store host functions (Pack) set up successfully");
        Ok(())
    }

    fn supports_composite(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(base_path: Option<&std::path::Path>) -> StoreHandler {
        StoreHandler::new(
            StoreHandlerConfig {
                base_path: base_path.map(|p| p.to_path_buf()),
                store_id: None,
            },
            None,
        )
    }

    fn child(
        base_path: Option<&std::path::Path>,
    ) -> theater::config::actor_manifest::HandlerConfig {
        theater::config::actor_manifest::HandlerConfig::new(
            "store",
            StoreHandlerConfig {
                base_path: base_path.map(|p| p.to_path_buf()),
                store_id: Some("shared".to_string()),
            },
        )
    }

    #[test]
    fn child_base_path_must_stay_inside_spawner_base_path() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("root");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(base.path().join("outside")).unwrap();
        let parent = store(Some(&root));

        assert!(parent.check_child_config(&child(Some(&root))).is_ok());
        assert!(parent
            .check_child_config(&child(Some(&root.join("sub"))))
            .is_ok());
        assert!(parent
            .check_child_config(&child(Some(&root.join("new"))))
            .is_ok());

        for path in [
            std::path::PathBuf::from("/"),
            base.path().join("outside"),
            root.join("sub/../../outside"),
        ] {
            let err = parent.check_child_config(&child(Some(&path))).unwrap_err();
            assert!(err.contains("base_path"), "{}", err);
        }
        std::os::unix::fs::symlink(base.path().join("outside"), root.join("link")).unwrap();
        assert!(parent
            .check_child_config(&child(Some(&root.join("link"))))
            .is_err());
        // Unset is the default store under the theater home: outside the root.
        let err = parent.check_child_config(&child(None)).unwrap_err();
        assert!(err.contains("base_path is unset"), "{}", err);
    }

    #[test]
    fn child_of_default_store_spawner_cannot_name_a_base_path() {
        let parent = store(None);
        assert!(parent.check_child_config(&child(None)).is_ok());
        let err = parent
            .check_child_config(&child(Some(std::path::Path::new("/"))))
            .unwrap_err();
        assert!(err.contains("base_path"), "{}", err);
    }

    #[test]
    fn test_store_handler_creation() {
        let config = StoreHandlerConfig::default();
        let handler = StoreHandler::new(config, None);

        assert_eq!(handler.name(), "store");
        assert_eq!(
            handler.imports(),
            Some(vec!["theater:simple/store".to_string()])
        );
        assert_eq!(handler.exports(), None);
    }

    #[test]
    fn test_store_handler_clone() {
        let config = StoreHandlerConfig::default();
        let handler = StoreHandler::new(config, None);
        let cloned = handler.create_instance(None);

        assert_eq!(cloned.name(), "store");
    }

    #[test]
    fn test_store_interface_hash_determinism() {
        let interface1 = store_interface();
        let interface2 = store_interface();
        assert_eq!(interface1.hash(), interface2.hash());
    }

    #[test]
    fn test_store_handler_interface_hashes() {
        let config = StoreHandlerConfig::default();
        let handler = StoreHandler::new(config, None);

        let hashes = handler.interface_hashes();
        assert_eq!(hashes.len(), 1);
        assert_eq!(hashes[0].0, "theater:simple/store");

        // Hash should be non-zero
        assert!(!hashes[0].1.as_bytes().iter().all(|&b| b == 0));
    }
}
