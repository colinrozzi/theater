//! # Replay Handler
//!
//! The ReplayHandler drives full actor lifecycle replay from a recorded event chain.
//!
//! Given an expected chain (from a previous run), the ReplayHandler:
//! 1. Walks the expected chain and finds all WasmCall events
//! 2. For each WasmCall, calls the function via the actor handle with recorded params.
//!    Not for the first if it's init: that the runtime has queued, as any actor's
//! 3. WASM code runs for real, calling host functions
//! 4. The ReplayRecordingInterceptor returns recorded outputs for host calls AND records
//!    them to a new chain
//! 5. execute_call_pack records WasmCall/WasmResult events to the new chain
//! 6. After each function call completes, compares new chain hashes against expected
//! 7. If any hash mismatches, errors out immediately
//!
//! ## Usage
//!
//! ```ignore
//! // Load the expected chain from a previous run
//! let expected_chain = load_chain("actor_chain.json")?;
//!
//! // Create a handler registry with the replay handler and chain
//! let mut registry = HandlerRegistry::new();
//! registry.set_replay_chain(expected_chain.clone());
//! registry.register(ReplayHandler::new(expected_chain));
//!
//! // Run the actor - it will replay and verify hashes match
//! let runtime = TheaterRuntime::new(..., registry);
//! ```

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;
use tracing::info;

use crate::actor::handle::ActorHandle;
use crate::chain::ChainEvent;
use crate::events::wasm::WasmEventData;
use crate::events::ChainEventPayload;
use crate::handler::{Handler, HandlerContext, SharedActorInstance};
use crate::pack_bridge::{InterfaceImpl, TypeHash};
use crate::shutdown::ShutdownReceiver;

/// What the actor's init was called with, if its chain begins with that: the
/// first export called is init. The runtime queues this one, before the actor can
/// be found, and [`ReplayHandler`] the calls after it.
pub(crate) fn recorded_init(chain: &[ChainEvent]) -> Option<packr_core::abi::Value> {
    chain
        .iter()
        .find_map(wasm_call)
        .and_then(|(name, params)| (name == crate::actor::runtime::INIT_EXPORT).then_some(params))
}

/// The export called and its arguments, if that's what the event is.
fn wasm_call(event: &ChainEvent) -> Option<(String, packr_core::abi::Value)> {
    match crate::events::decode_chain_event_payload(&event.data)? {
        ChainEventPayload::Wasm(WasmEventData::WasmCall {
            function_name,
            params,
        }) => Some((function_name, params)),
        _ => None,
    }
}

/// Shared state for tracking replay position across all stub functions.
#[derive(Clone)]
pub struct ReplayState {
    /// The expected chain events
    events: Arc<Vec<ChainEvent>>,
    /// Current position in the chain
    position: Arc<Mutex<usize>>,
    /// List of interfaces discovered from the chain
    interfaces: Arc<Vec<String>>,
}

impl ReplayState {
    /// Create a new ReplayState from a chain of events.
    pub fn new(events: Vec<ChainEvent>) -> Self {
        // Extract unique interfaces from the chain events
        let interfaces: Vec<String> = events
            .iter()
            .filter_map(|event| {
                // Parse event_type to extract interface
                // Format: "interface/function" (e.g., "theater:simple/self/log")
                if event.event_type.contains('/') {
                    // Split off the function name, keep interface
                    let parts: Vec<&str> = event.event_type.rsplitn(2, '/').collect();
                    if parts.len() == 2 {
                        Some(parts[1].to_string())
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        Self {
            events: Arc::new(events),
            position: Arc::new(Mutex::new(0)),
            interfaces: Arc::new(interfaces),
        }
    }

    /// Get the current event.
    pub fn current_event(&self) -> Option<ChainEvent> {
        let pos = *self.position.lock().unwrap();
        self.events.get(pos).cloned()
    }

    /// Get the output for the current event.
    /// Assumes the event data contains a serialized HostFunctionCall.
    pub fn current_output(&self) -> Option<packr_core::abi::Value> {
        let event = self.current_event()?;
        let call = crate::events::decode_host_function_call(&event.data)?;
        Some(call.output)
    }

    /// Advance to the next event.
    pub fn advance(&self) {
        let mut pos = self.position.lock().unwrap();
        *pos += 1;
    }

    /// Get current position in the chain.
    pub fn current_position(&self) -> usize {
        *self.position.lock().unwrap()
    }

    /// Get total number of events.
    pub fn total_events(&self) -> usize {
        self.events.len()
    }

    /// Check if replay is complete (all events consumed).
    pub fn is_complete(&self) -> bool {
        self.current_position() >= self.events.len()
    }

    /// Verify that an actual hash matches the expected hash at current position.
    pub fn verify_hash(&self, actual_hash: &[u8]) -> Result<(), String> {
        let pos = self.current_position();
        let expected = self
            .events
            .get(pos)
            .ok_or_else(|| format!("No expected event at position {}", pos))?;

        if actual_hash != expected.hash {
            return Err(format!(
                "Hash mismatch at position {}: expected {}, got {}",
                pos,
                hex::encode(&expected.hash),
                hex::encode(actual_hash)
            ));
        }

        Ok(())
    }

    /// Get the list of interfaces discovered from the chain.
    pub fn interfaces(&self) -> Vec<String> {
        (*self.interfaces).clone()
    }
}

/// Handler that drives full actor lifecycle replay from a recorded event chain.
///
/// The ReplayHandler walks the expected chain, calls each recorded WasmCall function,
/// and verifies that the new chain's hashes match the expected chain's hashes after
/// each call. Host function outputs are provided by the ReplayRecordingInterceptor.
#[derive(Clone)]
pub struct ReplayHandler {
    /// Replay state shared across all stub functions
    state: ReplayState,
}

impl ReplayHandler {
    /// Create a new ReplayHandler from a chain of events.
    ///
    /// The chain should be from a previous actor run, typically loaded from
    /// a saved chain file or retrieved from an actor's event history.
    pub fn new(expected_chain: Vec<ChainEvent>) -> Self {
        Self {
            state: ReplayState::new(expected_chain),
        }
    }

    /// Get the replay state for inspection.
    pub fn state(&self) -> &ReplayState {
        &self.state
    }

    /// Get progress as (current_position, total_events).
    pub fn progress(&self) -> (usize, usize) {
        (self.state.current_position(), self.state.total_events())
    }

    /// Get the interface declarations for this handler.
    ///
    /// ReplayHandler doesn't provide specific interfaces - it intercepts
    /// calls dynamically based on the recorded chain. Returns empty vec.
    pub fn interfaces(&self) -> Vec<InterfaceImpl> {
        vec![]
    }
}

impl Handler for ReplayHandler {
    fn create_instance(
        &self,
        _config: Option<&crate::config::actor_manifest::HandlerConfig>,
    ) -> Box<dyn Handler> {
        Box::new(self.clone())
    }

    fn setup(
        &mut self,
        actor_handle: ActorHandle,
        _actor_instance: SharedActorInstance,
        shutdown_receiver: ShutdownReceiver,
        mut event_rx: crate::handler::HandlerEventReceiver,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> {
        let expected_events = (*self.state.events).clone();

        Box::pin(async move {
            let total_expected = expected_events.len();
            let mut shutdown_rx = shutdown_receiver.receiver;

            // Collect WasmCall events to replay. Init is on the actor's queue
            // already, since before this handler was set up, so these come after
            // it. Its events are verified with the others, as `event_rx` was on
            // the chain before it runs.
            let init_is_queued = recorded_init(&expected_events).is_some();
            let calls_to_replay: Vec<(String, Vec<u8>)> = expected_events
                .iter()
                .filter_map(wasm_call)
                .skip(usize::from(init_is_queued))
                .map(|(function_name, params)| {
                    // Encode params Value back to CGRF bytes for the call
                    let params_bytes = packr_core::abi::encode(&params).unwrap_or_default();
                    (function_name, params_bytes)
                })
                .collect();

            info!(
                "Replay: found {} WasmCall events to replay after init, out of {} total events",
                calls_to_replay.len(),
                total_expected
            );

            // Set up streaming verification
            // Channel to signal divergence to the main loop
            let (divergence_tx, mut divergence_rx) = oneshot::channel::<String>();
            let expected_events_for_verify = expected_events.clone();

            // Spawn verification task that checks hashes as events are recorded
            let verification_task = tokio::spawn(async move {
                let mut verified_position = 0usize;

                loop {
                    match event_rx.recv().await {
                        Some((_actor_id, actual_event)) => {
                            if verified_position >= expected_events_for_verify.len() {
                                // More events than expected
                                let msg = format!(
                                    "Divergence: received event {} but expected chain has only {} events\n  extra event type: {}",
                                    verified_position + 1,
                                    expected_events_for_verify.len(),
                                    actual_event.event_type
                                );
                                let _ = divergence_tx.send(msg);
                                return verified_position;
                            }

                            let expected_event = &expected_events_for_verify[verified_position];
                            if actual_event.hash != expected_event.hash {
                                // Format hashes for readability (first 8 + last 8 hex chars)
                                let expected_hex = hex::encode(&expected_event.hash);
                                let actual_hex = hex::encode(&actual_event.hash);
                                let truncate_hash = |h: &str| {
                                    if h.len() > 16 {
                                        format!("{}..{}", &h[..8], &h[h.len() - 8..])
                                    } else {
                                        h.to_string()
                                    }
                                };

                                let msg = format!(
                                    "Divergence at event {} [{}]\n  expected: {}\n  actual:   {}",
                                    verified_position,
                                    expected_event.event_type,
                                    truncate_hash(&expected_hex),
                                    truncate_hash(&actual_hex)
                                );
                                let _ = divergence_tx.send(msg);
                                return verified_position;
                            }

                            verified_position += 1;

                            // Log progress every 10000 events
                            if verified_position % 10000 == 0 {
                                info!(
                                    "Replay: streaming verify progress {}/{}",
                                    verified_position,
                                    expected_events_for_verify.len()
                                );
                            }

                            // Check if we've verified all expected events
                            if verified_position >= expected_events_for_verify.len() {
                                info!("Replay: streaming verification complete - all {} events verified", verified_position);
                                return verified_position;
                            }
                        }
                        None => {
                            // Channel closed — verification stops.
                            return verified_position;
                        }
                    }
                }
            });

            let total_calls = calls_to_replay.len();
            for (call_num, (function_name, params)) in calls_to_replay.into_iter().enumerate() {
                // Log progress every 1000 calls
                if call_num % 1000 == 0 {
                    info!("Replay: progress {}/{} calls", call_num, total_calls);
                }

                // Check for divergence before each call
                match divergence_rx.try_recv() {
                    Ok(msg) => {
                        return Err(anyhow::anyhow!("Replay stopped: {}", msg));
                    }
                    Err(oneshot::error::TryRecvError::Closed) => {
                        // Verification task ended - continue, will check at end
                    }
                    Err(oneshot::error::TryRecvError::Empty) => {
                        // No divergence yet - continue
                    }
                }

                let call_result = tokio::select! {
                    result = actor_handle.call_function_pack_void(function_name.clone(), params) => result,
                    _ = &mut shutdown_rx => {
                        info!("Replay: shutdown received, stopping at call {}", call_num);
                        return Ok(());
                    }
                };

                if let Err(e) = call_result {
                    return Err(anyhow::anyhow!(
                        "Replay failed at {} (call {}): {:?}",
                        function_name,
                        call_num,
                        e
                    ));
                }
            }

            // Wait for verification task to complete
            // (nor longer than the actor: its init, which nobody here waited for,
            // may have failed, or not be over)
            let verified_count = tokio::select! {
                biased;
                verified = verification_task => {
                    verified.map_err(|e| anyhow::anyhow!("Verification task panicked: {:?}", e))?
                }
                _ = &mut shutdown_rx => {
                    if let Ok(msg) = divergence_rx.try_recv() {
                        return Err(anyhow::anyhow!("Replay failed: {}", msg));
                    }
                    info!("Replay: shutdown received before all events were verified");
                    return Ok(());
                }
            };

            // Final check for any divergence message
            if let Ok(msg) = divergence_rx.try_recv() {
                return Err(anyhow::anyhow!("Replay failed: {}", msg));
            }

            // Verify we got all expected events
            if verified_count != total_expected {
                return Err(anyhow::anyhow!(
                    "Replay produced {} events, expected {}",
                    verified_count,
                    total_expected
                ));
            }

            info!(
                "Replay complete: {}/{} events verified via streaming",
                total_expected, total_expected
            );
            Ok(())
        })
    }

    fn register_host_functions(
        &mut self,
        _imports: &mut packr_core::HostImports,
        _ctx: &mut HandlerContext,
    ) -> anyhow::Result<()> {
        // Host function interception is handled by ReplayRecordingInterceptor at the Pack level.
        // No stub functions needed here.
        Ok(())
    }

    fn name(&self) -> &str {
        "replay"
    }

    fn imports(&self) -> Option<Vec<String>> {
        // Return None to indicate "match all imports"
        // The ReplayHandler will register stubs for any unsatisfied imports
        None
    }

    fn exports(&self) -> Option<Vec<String>> {
        // Replay handler doesn't expect any exports
        None
    }

    fn interface_hashes(&self) -> Vec<(String, TypeHash)> {
        // ReplayHandler intercepts calls dynamically, no specific interfaces
        vec![]
    }

    fn supports_composite(&self) -> bool {
        // Mark as supporting composite even though implementation is pending
        // This allows the handler to be registered and will log warnings when used
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_replay_state_creation() {
        let events = vec![ChainEvent {
            hash: vec![1, 2, 3, 4],
            parent_hash: None,
            event_type: "theater:simple/self/log".to_string(),
            data: vec![],
        }];

        let state = ReplayState::new(events);
        assert_eq!(state.current_position(), 0);
        assert_eq!(state.total_events(), 1);
        assert!(!state.is_complete());

        let interfaces = state.interfaces();
        assert!(interfaces.contains(&"theater:simple/self".to_string()));
    }

    #[test]
    fn test_replay_state_advance() {
        let events = vec![
            ChainEvent {
                hash: vec![1, 2, 3, 4],
                parent_hash: None,
                event_type: "test".to_string(),
                data: vec![],
            },
            ChainEvent {
                hash: vec![5, 6, 7, 8],
                parent_hash: Some(vec![1, 2, 3, 4]),
                event_type: "test2".to_string(),
                data: vec![],
            },
        ];

        let state = ReplayState::new(events);
        assert_eq!(state.current_position(), 0);

        state.advance();
        assert_eq!(state.current_position(), 1);

        state.advance();
        assert_eq!(state.current_position(), 2);
        assert!(state.is_complete());
    }

    #[test]
    fn test_replay_handler_creation() {
        let events = vec![ChainEvent {
            hash: vec![1, 2, 3, 4],
            parent_hash: None,
            event_type: "theater:simple/self/log".to_string(),
            data: vec![],
        }];

        let handler = ReplayHandler::new(events);
        assert_eq!(handler.state().total_events(), 1);

        let (current, total) = handler.progress();
        assert_eq!(current, 0);
        assert_eq!(total, 1);
    }

    #[test]
    fn test_replay_handler_interface_hashes() {
        let events = vec![ChainEvent {
            hash: vec![1, 2, 3, 4],
            parent_hash: None,
            event_type: "theater:simple/self/log".to_string(),
            data: vec![],
        }];

        let handler = ReplayHandler::new(events);

        // ReplayHandler has no specific interfaces
        let hashes = handler.interface_hashes();
        assert!(hashes.is_empty());

        // interfaces() should also be empty
        assert!(handler.interfaces().is_empty());
    }
}
