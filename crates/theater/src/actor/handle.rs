//! # Actor Handle
//!
//! This module provides the `ActorHandle` type, which serves as the primary interface
//! for interacting with actors in the Theater system.

use std::future::Future;
use std::time::{Duration, Instant};

use anyhow::Result;

use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tracing::{error, warn};

use crate::actor::types::{ActorError, ActorOperation, DEFAULT_OPERATION_TIMEOUT};
use crate::id::TheaterId;
use crate::pack_bridge::{self, InterfaceHash, Value};

use super::types::{ActorControl, ActorInfo};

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

/// Waits for a queued call's answer.
async fn call_answer(
    answer: oneshot::Receiver<Result<Vec<u8>, ActorError>>,
) -> Result<Value, ActorError> {
    match timeout(DEFAULT_OPERATION_TIMEOUT, answer).await {
        Ok(result) => match result {
            Ok(inner) => {
                let result_bytes = inner?;
                if result_bytes.is_empty() {
                    Ok(pack_bridge::Value::Tuple(vec![]))
                } else {
                    pack_bridge::decode_value(&result_bytes).map_err(|e| {
                        error!("Failed to decode result: {}", e);
                        ActorError::SerializationError
                    })
                }
            }
            Err(e) => {
                error!("Channel closed while waiting for response: {:?}", e);
                Err(ActorError::ChannelClosed)
            }
        },
        Err(_) => {
            error!("Operation timed out after {:?}", DEFAULT_OPERATION_TIMEOUT);
            Err(ActorError::OperationTimeout(
                DEFAULT_OPERATION_TIMEOUT.as_secs(),
            ))
        }
    }
}

/// # ActorHandle
///
/// A handle to an actor in the Theater system, providing methods to interact with the actor.
///
/// ## Purpose
///
/// ActorHandle provides a high-level interface for communicating with actors, managing their
/// lifecycle, and accessing their state and events. It encapsulates the details of message
/// passing and synchronization between the caller and the actor's execution environment.
#[derive(Clone, Debug)]
pub struct ActorHandle {
    operation_tx: mpsc::Sender<ActorOperation>,
    info_tx: mpsc::Sender<ActorInfo>,
    control_tx: mpsc::Sender<ActorControl>,
}

impl ActorHandle {
    /// Creates a new ActorHandle with the given operation channel.
    ///
    /// ## Parameters
    ///
    /// * `operation_tx` - The sender side of a channel used to send operations to the actor.
    ///
    /// ## Returns
    ///
    /// A new ActorHandle instance.
    pub fn new(
        operation_tx: mpsc::Sender<ActorOperation>,
        info_tx: mpsc::Sender<ActorInfo>,
        control_tx: mpsc::Sender<ActorControl>,
    ) -> Self {
        Self {
            operation_tx,
            info_tx,
            control_tx,
        }
    }

    /// Starts a set-up actor: calls its `theater:simple/actor.init` with
    /// `init_state`, from which it builds its in-module state. Once this
    /// returns, the call is queued, ahead of any that come later; what it
    /// returns is init's result, to wait for or not. An init that fails ends
    /// the actor.
    pub async fn init(
        &self,
        actor_id: TheaterId,
        init_state: Value,
    ) -> Result<impl Future<Output = Result<Value, ActorError>> + Send + 'static, ActorError> {
        let started = Instant::now();
        let answer = self
            .queue_call("theater:simple/actor.init".to_string(), &init_state)
            .await?;
        Ok(async move {
            let init = call_answer(answer);
            tokio::pin!(init);

            // Warn periodically while init has not returned. A normal init never
            // trips the timer.
            let mut watchdog = tokio::time::interval(INIT_WATCHDOG_WARN_INTERVAL);
            watchdog.tick().await; // first tick is immediate; discard it
            loop {
                tokio::select! {
                    result = &mut init => return result,
                    _ = watchdog.tick() => {
                        warn!(
                            phase = "runtime.init",
                            actor_id = %actor_id,
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "actor.init has not returned after {}s and the actor is not yet \
                             serving — the guest may be spinning or thrashing in its entry/init \
                             (e.g. a runaway composite_abi decode or bundled-allocator growth); \
                             check for a runaway init",
                            started.elapsed().as_secs(),
                        );
                    }
                }
            }
        })
    }

    /// Calls a function on the actor with Pack-native Value params and return.
    ///
    /// ## Parameters
    ///
    /// * `name` - The name of the function to call on the actor.
    /// * `params` - The parameters as a Pack `Value` (preserves structured type info).
    ///
    /// ## Returns
    ///
    /// * `Ok(Value)` - The return value from the function call as a Pack `Value`.
    /// * `Err(ActorError)` - An error occurred during the function call.
    pub async fn call_function(&self, name: String, params: Value) -> Result<Value, ActorError> {
        call_answer(self.queue_call(name, &params).await?).await
    }

    /// Puts a call on the actor's queue. Its answer comes on the receiver.
    async fn queue_call(
        &self,
        name: String,
        params: &Value,
    ) -> Result<oneshot::Receiver<Result<Vec<u8>, ActorError>>, ActorError> {
        let (tx, rx) = oneshot::channel();

        let params_bytes = pack_bridge::encode_value(params).map_err(|e| {
            error!("Failed to encode params: {}", e);
            ActorError::SerializationError
        })?;
        // NB: for actor.init the params here are the EMPTY tuple — the actor's
        // `state` is prepended later in pack_bridge::call_function_with_value,
        // which is where the init-input encode-dump lives (the real decoder input).

        self.operation_tx
            .send(ActorOperation::CallFunctionPack {
                name,
                params: params_bytes,
                response_tx: tx,
            })
            .await
            .map_err(|e| {
                error!("Failed to send operation: {}", e);
                ActorError::ChannelClosed
            })?;

        Ok(rx)
    }

    /// Call a function with pre-encoded Pack ABI params, discarding the return value.
    ///
    /// Routes through `CallFunctionPack` which decodes the Pack ABI bytes back to
    /// a structured Value before passing to the wasm module.
    pub async fn call_function_pack_void(
        &self,
        name: String,
        params: Vec<u8>,
    ) -> Result<(), ActorError> {
        let (tx, rx) = oneshot::channel();

        self.operation_tx
            .send(ActorOperation::CallFunctionPack {
                name: name.clone(),
                params,
                response_tx: tx,
            })
            .await
            .map_err(|e| {
                error!("Failed to send operation: {}", e);
                ActorError::ChannelClosed
            })?;

        match timeout(DEFAULT_OPERATION_TIMEOUT, rx).await {
            Ok(result) => match result {
                Ok(inner_result) => match inner_result {
                    Ok(_) => Ok(()),
                    Err(e) => {
                        error!("Function call '{}' failed: {:?}", name, e);
                        Err(e)
                    }
                },
                Err(_) => {
                    error!("Channel closed while waiting for function call '{}'", name);
                    Err(ActorError::ChannelClosed)
                }
            },
            Err(_) => {
                error!("Operation timed out after {:?}", DEFAULT_OPERATION_TIMEOUT);
                Err(ActorError::OperationTimeout(
                    DEFAULT_OPERATION_TIMEOUT.as_secs(),
                ))
            }
        }
    }

    /// Retrieves the current state of the actor.
    ///
    /// ## Purpose
    ///
    /// This method allows access to the actor's current state, which is useful for
    /// inspecting the actor's internal data or for backup purposes.
    ///
    /// ## Returns
    ///
    /// * `Ok(Value)` - The actor's current state as a Value.
    /// * `Err(ActorError)` - An error occurred while retrieving the state.
    pub async fn get_state(&self) -> Result<Value, ActorError> {
        let (tx, rx) = oneshot::channel();

        self.info_tx
            .send(ActorInfo::GetState { response_tx: tx })
            .await
            .map_err(|e| {
                error!("Failed to send GetState operation: {}", e);
                ActorError::ChannelClosed
            })?;

        match timeout(DEFAULT_OPERATION_TIMEOUT, rx).await {
            Ok(result) => result.map_err(|e| {
                error!(
                    "Channel closed while waiting for GetState response: {:?}",
                    e
                );
                ActorError::ChannelClosed
            })?,
            Err(_) => {
                error!(
                    "GetState operation timed out after {:?}",
                    DEFAULT_OPERATION_TIMEOUT
                );
                Err(ActorError::OperationTimeout(
                    DEFAULT_OPERATION_TIMEOUT.as_secs(),
                ))
            }
        }
    }

    /// Initiates an orderly shutdown of the actor.
    ///
    /// ## Purpose
    ///
    /// This method requests that the actor shut down gracefully, allowing it to
    /// complete any in-progress operations and perform any necessary cleanup.
    ///
    /// ## Returns
    ///
    /// * `Ok(())` - The actor was successfully shut down.
    /// * `Err(ActorError)` - An error occurred during the shutdown process.
    pub async fn shutdown(&self) -> Result<(), ActorError> {
        let (tx, rx) = oneshot::channel();

        self.control_tx
            .send(ActorControl::Shutdown { response_tx: tx })
            .await
            .map_err(|e| {
                error!("Failed to send Shutdown operation: {}", e);
                ActorError::ChannelClosed
            })?;

        match timeout(DEFAULT_OPERATION_TIMEOUT, rx).await {
            Ok(result) => result.map_err(|e| {
                error!(
                    "Channel closed while waiting for Shutdown response: {:?}",
                    e
                );
                ActorError::ChannelClosed
            })?,
            Err(_) => {
                error!(
                    "Shutdown operation timed out after {:?}",
                    DEFAULT_OPERATION_TIMEOUT
                );
                Err(ActorError::OperationTimeout(
                    DEFAULT_OPERATION_TIMEOUT.as_secs(),
                ))
            }
        }
    }

    /// Retrieves the interface hashes for all exported interfaces.
    ///
    /// ## Purpose
    ///
    /// This method queries the actor's Pack metadata to get the interface hashes
    /// for all exported interfaces. These hashes can be used for O(1) compatibility
    /// checking between actors.
    ///
    /// ## Returns
    ///
    /// * `Ok(Vec<InterfaceHash>)` - The list of exported interface hashes.
    /// * `Err(ActorError)` - An error occurred while retrieving the hashes.
    pub async fn get_export_hashes(&self) -> Result<Vec<InterfaceHash>, ActorError> {
        let (tx, rx) = oneshot::channel();

        self.info_tx
            .send(ActorInfo::GetExportHashes { response_tx: tx })
            .await
            .map_err(|e| {
                error!("Failed to send GetExportHashes operation: {}", e);
                ActorError::ChannelClosed
            })?;

        match timeout(DEFAULT_OPERATION_TIMEOUT, rx).await {
            Ok(result) => result.map_err(|e| {
                error!(
                    "Channel closed while waiting for GetExportHashes response: {:?}",
                    e
                );
                ActorError::ChannelClosed
            })?,
            Err(_) => {
                error!(
                    "GetExportHashes operation timed out after {:?}",
                    DEFAULT_OPERATION_TIMEOUT
                );
                Err(ActorError::OperationTimeout(
                    DEFAULT_OPERATION_TIMEOUT.as_secs(),
                ))
            }
        }
    }
}
