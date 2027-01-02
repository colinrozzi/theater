//! # Lifecycle-Relationship Handler
//!
//! The actor-facing surface over lifecycle relationships. An actor attaches a
//! directed relationship to another actor (the *subject*), always as itself
//! (self-service):
//!
//! - [`link`] / `unlink` — **fate-sharing**: when the subject terminates
//!   abnormally (anything but `Completed`), the linking actor is stopped (cause
//!   `PeerKilled`).
//! - [`monitor`] / `unmonitor` — **watching**: the subject's terminal event is
//!   delivered to the actor's `handle-actor-event` export.
//!
//! Both are the *same* mechanism: `link`/`monitor` subscribe this actor's
//! handler to the subject's chain (via `SubscribeToActor`) and record a
//! `{ filter, target }`. The handler's drainer matches every subject event
//! host-side (`packr_abi::Pattern`) and **acts by target** — `StopSelf` → ask
//! the runtime to stop this actor (`PeerTerminated`), `DeliverToWasm` → queue a
//! call to the export, made by the handler's deliverer. The runtime is not in
//! this path; fate and watching both flow chain → handler → (stop | wasm).
//!
//! The drainer never waits on the actor's wasm, so a slow or busy watcher
//! can't hold up the actors it watches. The delivery queue holds
//! [`DELIVERY_QUEUE_CAP`] events; past that, events are dropped and counted,
//! and the next delivery for that subject is preceded by one with event-type
//! `monitor-dropped:<n>` and empty data. Terminal events are never dropped.
//! An actor can't link to or monitor itself.
//!
//! `link` keys on an abnormal termination (`abnormal_termination()`), and a
//! bare `monitor` on any termination, so the watcher's wasm runs once, when the
//! subject dies. [`monitor-filtered`](Handler) lets a
//! caller supply its own `packr_abi::Pattern` (crossing the wasm↔host boundary
//! as a serialized `value`) — e.g. `Pattern::any()` for the whole chain —
//! otherwise identical to `monitor`.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use tracing::{error, info};

use theater::actor::handle::ActorHandle;
use theater::chain::ChainEvent;
use theater::events::decode_chain_event_payload;
use theater::handler::{Handler, HandlerContext, MonitorUnborn, SharedActorInstance};
use theater::id::TheaterId;
use theater::messages::{SubscribeReply, TheaterCommand};
use theater::shutdown::ShutdownReceiver;
use theater::subscription::{abnormal_termination, any_termination, Target};
use tokio::sync::mpsc;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{oneshot, Notify};

use theater::pack_bridge::{
    pact_result_host_fn, parse_pact, InterfaceImpl, Pattern, TypeHash, Value,
};

/// Import side: `link`/`monitor` host functions the actor calls.
const LIFECYCLE_PACT: &str = include_str!("../lifecycle.pact");
/// Export side: the `handle-actor-event` callback the actor implements. The
/// canonical contract source; exports are matched by name (`has_export`), so
/// this is consumed by the test + downstream actors rather than the handler.
#[allow(dead_code)]
const LIFECYCLE_HANDLERS_PACT: &str = include_str!("../lifecycle-handlers.pact");

/// A relationship this actor holds against one subject: a match-any filter and
/// what to do on a match.
struct LocalSub {
    filter: Vec<Pattern>,
    target: Target,
}

/// subject → this actor's subscriptions on it. One chain subscription per
/// subject serves all of them (subscribe on the first, unsubscribe on the last).
type Subs = Arc<Mutex<HashMap<TheaterId, Vec<LocalSub>>>>;
/// The monitor/link delivery receiver, taken by `setup` once.
type EventRx = Arc<Mutex<Option<mpsc::Receiver<(TheaterId, ChainEvent)>>>>;

fn lifecycle_interface() -> InterfaceImpl {
    let pact = parse_pact(LIFECYCLE_PACT).expect("embedded lifecycle.pact should be valid");
    InterfaceImpl::from_pact(&pact)
}

#[allow(dead_code)]
fn lifecycle_handlers_interface() -> InterfaceImpl {
    let pact = parse_pact(LIFECYCLE_HANDLERS_PACT)
        .expect("embedded lifecycle-handlers.pact should be valid");
    InterfaceImpl::from_pact(&pact)
}

/// Handler providing `theater:simple/lifecycle` (link / monitor) to actors.
///
/// Per-actor state is **fresh per instance** — `create_instance` builds a new
/// one rather than cloning shared `Arc`s (cf. the handler-clone-shares-state
/// trap).
pub struct LifecycleHandler {
    theater_tx: UnboundedSender<TheaterCommand>,
    /// Chain-subscriber sender handed to the subjects this actor relates to;
    /// their events arrive on `event_rx` (drained by `setup`).
    event_tx: mpsc::Sender<(TheaterId, ChainEvent)>,
    event_rx: EventRx,
    /// This actor's relationships, keyed by subject.
    subs: Subs,
    /// This actor's own id, learned when it first calls link/monitor — needed to
    /// name itself in a `StopSelf` (`PeerTerminated`) request.
    self_id: Arc<Mutex<Option<TheaterId>>>,
}

impl LifecycleHandler {
    pub fn new(theater_tx: UnboundedSender<TheaterCommand>) -> Self {
        Self::fresh(theater_tx)
    }

    fn fresh(theater_tx: UnboundedSender<TheaterCommand>) -> Self {
        let (event_tx, event_rx) = mpsc::channel(1024);
        Self {
            theater_tx,
            event_tx,
            event_rx: Arc::new(Mutex::new(Some(event_rx))),
            subs: Arc::new(Mutex::new(HashMap::new())),
            self_id: Arc::new(Mutex::new(None)),
        }
    }

    pub fn interfaces(&self) -> Vec<InterfaceImpl> {
        vec![lifecycle_interface()]
    }
}

/// Parse the `subject` string argument (an actor id) from a lifecycle call.
fn parse_subject(input: &Value) -> Result<TheaterId, Value> {
    match input {
        Value::String(s) => TheaterId::from_str(s)
            .map_err(|_| Value::String(format!("invalid subject actor id: {s}"))),
        _ => Err(Value::String("expected subject actor id (string)".into())),
    }
}

/// Split a `monitor-filtered(subject: string, filter: value)` call into its
/// subject (kept as a `Value::String` for [`add_subscription`] to re-parse, same
/// as `monitor`) and a decoded [`Pattern`]. `filter` is a serialized
/// `packr_abi::Pattern`, decoded via its `TryFrom<Value>`; a malformed pattern
/// becomes a clean `Err(String)` rather than a host trap.
fn parse_monitor_filtered(input: Value) -> Result<(Value, Pattern), Value> {
    let mut args = match input {
        Value::Tuple(args) if args.len() == 2 => args,
        _ => {
            return Err(Value::String(
                "expected (subject: string, filter: value)".into(),
            ))
        }
    };
    let filter_value = args.remove(1);
    let subject = args.remove(0);
    if !matches!(subject, Value::String(_)) {
        return Err(Value::String("expected subject actor id (string)".into()));
    }
    let filter = Pattern::try_from(filter_value)
        .map_err(|e| Value::String(format!("invalid filter pattern: {e}")))?;
    Ok((subject, filter))
}

impl Handler for LifecycleHandler {
    fn create_instance(
        &self,
        _config: Option<&theater::config::actor_manifest::HandlerConfig>,
    ) -> Box<dyn Handler> {
        Box::new(Self::fresh(self.theater_tx.clone()))
    }

    fn setup(
        &mut self,
        actor_handle: ActorHandle,
        actor_instance: SharedActorInstance,
        mut shutdown_receiver: ShutdownReceiver,
        _event_rx: theater::handler::HandlerEventReceiver,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> {
        let event_rx_opt = self.event_rx.lock().unwrap().take();
        let subs = self.subs.clone();
        let self_id = self.self_id.clone();
        let theater_tx = self.theater_tx.clone();

        Box::pin(async move {
            let Some(mut event_rx) = event_rx_opt else {
                shutdown_receiver.wait_for_shutdown().await;
                return Ok(());
            };

            // Two halves, so a watcher's wasm never back-pressures its subjects
            // (theater#235 §1.2). The drainer reads the chain channel
            // continuously, matches in the host, acts on links at once, and
            // queues monitor deliveries; the deliverer makes the wasm calls.
            let queue = Arc::new(Mutex::new(DeliveryQueue::default()));
            let notify = Arc::new(Notify::new());

            let drainer = {
                let queue = queue.clone();
                let notify = notify.clone();
                async move {
                    let terminated = any_termination();
                    while let Some((subject_id, event)) = event_rx.recv().await {
                        // The Pattern does all filtering: `link` and a bare
                        // `monitor` key on termination, `monitor-filtered` on
                        // the caller's pattern. Every delivered event is
                        // decoded and matched.
                        let value = match decode_chain_event_payload(&event.data) {
                            Some(payload) => Value::from(payload),
                            None => continue,
                        };
                        let is_terminal = terminated.matches(&value);
                        let matched: Vec<Target> = {
                            let mut subs = subs.lock().unwrap();
                            let matched = subs
                                .get(&subject_id)
                                .map(|list| {
                                    list.iter()
                                        .filter(|s| s.filter.iter().any(|p| p.matches(&value)))
                                        .map(|s| s.target.clone())
                                        .collect()
                                })
                                .unwrap_or_default();
                            // The terminal event is the subject's last: forget
                            // it, so a later link/monitor of it asks the runtime
                            // again (and gets `err`) instead of silently reusing
                            // a dead subscription.
                            if is_terminal {
                                subs.remove(&subject_id);
                            }
                            matched
                        };
                        let mut deliver = false;
                        for target in matched {
                            match target {
                                Target::StopSelf => {
                                    // Fate: this actor is peer-killed by `subject_id`.
                                    let me = *self_id.lock().unwrap();
                                    if let Some(me) = me {
                                        let _ = theater_tx.send(TheaterCommand::PeerTerminated {
                                            actor_id: me,
                                            peer: subject_id,
                                        });
                                    }
                                }
                                // whether the actor exports the callback is the
                                // deliverer's to find out, never the drainer's
                                Target::DeliverToWasm => deliver = true,
                            }
                        }
                        // One delivery per event, however many monitors of
                        // this subject matched it.
                        if deliver && queue.lock().unwrap().push(subject_id, event, is_terminal) {
                            notify.notify_one();
                        }
                    }
                }
            };

            let deliverer = async move {
                // Does this actor implement the monitor callback? Asked at the
                // first delivery, here and not in the drainer: it takes the
                // instance lock, which the actor's init holds for its whole
                // call, and a drainer waiting on it stops draining, so the
                // subjects' chains back up and freeze them (edb7ad4d).
                let mut has_callback: Option<bool> = None;
                loop {
                    let next = queue.lock().unwrap().pop();
                    let Some((subject_id, event, dropped)) = next else {
                        notify.notified().await;
                        continue;
                    };
                    let has = match has_callback {
                        Some(has) => has,
                        None => {
                            let mut guard = actor_instance.write().await;
                            let has = match guard.as_mut() {
                                Some(inst) => inst
                                    .has_export(
                                        "theater:simple/lifecycle-handlers",
                                        "handle-actor-event",
                                    )
                                    .await
                                    .unwrap_or(false),
                                None => false,
                            };
                            has_callback = Some(has);
                            has
                        }
                    };
                    if !has {
                        continue;
                    }
                    if dropped > 0 {
                        deliver_to_wasm(
                            &actor_handle,
                            subject_id,
                            format!("monitor-dropped:{dropped}"),
                            Vec::new(),
                        )
                        .await;
                    }
                    deliver_to_wasm(&actor_handle, subject_id, event.event_type, event.data).await;
                }
            };

            tokio::select! {
                _ = drainer => {}
                _ = deliverer => {}
                _ = &mut shutdown_receiver.receiver => {}
            }
            Ok(())
        })
    }

    fn register_host_functions(
        &mut self,
        imports: &mut theater::pack_bridge::HostImports,
        ctx: &mut HandlerContext,
    ) -> anyhow::Result<()> {
        if ctx.is_satisfied("theater:simple/lifecycle") {
            return Ok(());
        }

        let id = ctx
            .actor_id
            .ok_or_else(|| anyhow::anyhow!("actor_id not set in HandlerContext"))?;

        let link = (
            self.theater_tx.clone(),
            self.event_tx.clone(),
            self.subs.clone(),
            self.self_id.clone(),
        );
        let monitor = (
            self.theater_tx.clone(),
            self.event_tx.clone(),
            self.subs.clone(),
            self.self_id.clone(),
        );
        let monitor_filtered = (
            self.theater_tx.clone(),
            self.event_tx.clone(),
            self.subs.clone(),
            self.self_id.clone(),
        );
        // For the actor's other handlers, such as runtime's `spawn`.
        ctx.monitor.set(Arc::new(Unborn {
            id,
            event_tx: self.event_tx.clone(),
            subs: self.subs.clone(),
            self_id: self.self_id.clone(),
        }));
        let unlink = (
            self.theater_tx.clone(),
            self.event_tx.clone(),
            self.subs.clone(),
        );
        let unmonitor = (
            self.theater_tx.clone(),
            self.event_tx.clone(),
            self.subs.clone(),
        );

        // link(subject) -> result<_, string>
        imports.define(
            "theater:simple/lifecycle",
            "link",
            pact_result_host_fn(move |input: Value| {
                let (theater_tx, event_tx, subs, self_id) = link.clone();
                async move {
                    add_subscription(
                        id,
                        &input,
                        &theater_tx,
                        event_tx,
                        &subs,
                        &self_id,
                        abnormal_termination(),
                        Target::StopSelf,
                    )
                    .await
                }
            }),
        );
        // monitor(subject) -> result<_, string>
        // A bare monitor is terminal-only: the watcher's wasm runs once, when
        // the subject dies, so deliveries can't cause more deliveries (two
        // actors monitoring each other can't feed each other events). For the
        // whole chain, use `monitor-filtered(subject, any)`.
        imports.define(
            "theater:simple/lifecycle",
            "monitor",
            pact_result_host_fn(move |input: Value| {
                let (theater_tx, event_tx, subs, self_id) = monitor.clone();
                async move {
                    add_subscription(
                        id,
                        &input,
                        &theater_tx,
                        event_tx,
                        &subs,
                        &self_id,
                        vec![any_termination()],
                        Target::DeliverToWasm,
                    )
                    .await
                }
            }),
        );
        // monitor-filtered(subject, filter) -> result<_, string>
        // Like `monitor`, but the caller supplies the match filter (a serialized
        // `packr_abi::Pattern`) instead of the terminal-only `any_termination()`.
        imports.define(
            "theater:simple/lifecycle",
            "monitor-filtered",
            pact_result_host_fn(move |input: Value| {
                let (theater_tx, event_tx, subs, self_id) = monitor_filtered.clone();
                async move {
                    let (subject, filter) = parse_monitor_filtered(input)?;
                    add_subscription(
                        id,
                        &subject,
                        &theater_tx,
                        event_tx,
                        &subs,
                        &self_id,
                        vec![filter],
                        Target::DeliverToWasm,
                    )
                    .await
                }
            }),
        );
        // unlink(subject) -> result<_, string>
        imports.define(
            "theater:simple/lifecycle",
            "unlink",
            pact_result_host_fn(move |input: Value| {
                let (theater_tx, event_tx, subs) = unlink.clone();
                async move {
                    remove_subscription(&input, &theater_tx, event_tx, &subs, Target::StopSelf)
                }
            }),
        );
        // unmonitor(subject) -> result<_, string>
        imports.define(
            "theater:simple/lifecycle",
            "unmonitor",
            pact_result_host_fn(move |input: Value| {
                let (theater_tx, event_tx, subs) = unmonitor.clone();
                async move {
                    remove_subscription(&input, &theater_tx, event_tx, &subs, Target::DeliverToWasm)
                }
            }),
        );
        ctx.mark_satisfied("theater:simple/lifecycle");
        info!("lifecycle handler host functions registered");
        Ok(())
    }

    fn supports_composite(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "lifecycle"
    }

    fn imports(&self) -> Option<Vec<String>> {
        let mut imports: Vec<String> = self
            .interfaces()
            .iter()
            .map(|i| i.name().to_string())
            .collect();
        imports.push("theater:simple/types".to_string());
        Some(imports)
    }

    fn exports(&self) -> Option<Vec<String>> {
        Some(vec!["theater:simple/lifecycle-handlers".to_string()])
    }

    fn interface_hashes(&self) -> Vec<(String, TypeHash)> {
        self.interfaces()
            .iter()
            .map(|i| (i.name().to_string(), i.hash()))
            .collect()
    }

    fn interfaces(&self) -> Vec<InterfaceImpl> {
        vec![lifecycle_interface()]
    }
}

/// How many monitor deliveries may wait for the actor's wasm before further
/// ones are dropped (and counted).
const DELIVERY_QUEUE_CAP: usize = 256;

/// Monitor deliveries waiting for the actor's wasm, filled by the handler's
/// drainer and emptied by its deliverer.
#[derive(Default)]
struct DeliveryQueue {
    items: VecDeque<(TheaterId, ChainEvent)>,
    /// Events dropped on overflow, per subject, not yet reported.
    dropped: HashMap<TheaterId, u64>,
}

impl DeliveryQueue {
    /// Queue a delivery; returns whether it was queued. Past
    /// [`DELIVERY_QUEUE_CAP`] the event is dropped and counted, except a
    /// terminal event, which is always queued (there is one per subject).
    fn push(&mut self, subject: TheaterId, event: ChainEvent, terminal: bool) -> bool {
        if terminal || self.items.len() < DELIVERY_QUEUE_CAP {
            self.items.push_back((subject, event));
            true
        } else {
            *self.dropped.entry(subject).or_default() += 1;
            false
        }
    }

    /// The next delivery, with the number of that subject's events dropped
    /// since its last delivery (reported to the actor first).
    fn pop(&mut self) -> Option<(TheaterId, ChainEvent, u64)> {
        let (subject, event) = self.items.pop_front()?;
        let dropped = self.dropped.remove(&subject).unwrap_or(0);
        Some((subject, event, dropped))
    }
}

/// `handle-actor-event`'s arguments. The data is one buffer, not a `Value` a
/// byte: an event holds whatever its actor read or sent, which can be megabytes.
fn event_params(subject: TheaterId, event_type: String, data: Vec<u8>) -> Value {
    Value::Tuple(vec![
        Value::String(subject.to_string()),
        Value::String(event_type),
        Value::Bytes(data),
    ])
}

/// Call the actor's `handle-actor-event(subject, event-type, data)`.
async fn deliver_to_wasm(
    actor_handle: &ActorHandle,
    subject: TheaterId,
    event_type: String,
    data: Vec<u8>,
) {
    let params = event_params(subject, event_type, data);
    if let Err(e) = actor_handle
        .call_function(
            "theater:simple/lifecycle-handlers.handle-actor-event".to_string(),
            params,
        )
        .await
    {
        error!("handle-actor-event delivery failed: {}", e);
    }
}

/// [`subscribe`] for a host function: `input` names the subject.
#[allow(clippy::too_many_arguments)]
async fn add_subscription(
    id: TheaterId,
    input: &Value,
    theater_tx: &UnboundedSender<TheaterCommand>,
    event_tx: mpsc::Sender<(TheaterId, ChainEvent)>,
    subs: &Subs,
    self_id: &Arc<Mutex<Option<TheaterId>>>,
    filter: Vec<Pattern>,
    target: Target,
) -> Result<Value, Value> {
    let subject = parse_subject(input)?;
    subscribe(
        id, subject, theater_tx, event_tx, subs, self_id, filter, target,
    )
    .await
    .map(|()| Value::Tuple(vec![]))
    .map_err(Value::String)
}

/// Record a `{filter, target}` for the caller against `subject`, subscribing
/// this handler to the subject's chain on the first subscription to it.
///
/// The first subscription waits for the runtime's [`SubscribeReply`]: an unknown
/// or already-terminated subject is an `err`, and the local entry is removed.
#[allow(clippy::too_many_arguments)]
async fn subscribe(
    id: TheaterId,
    subject: TheaterId,
    theater_tx: &UnboundedSender<TheaterCommand>,
    event_tx: mpsc::Sender<(TheaterId, ChainEvent)>,
    subs: &Subs,
    self_id: &Arc<Mutex<Option<TheaterId>>>,
    filter: Vec<Pattern>,
    target: Target,
) -> Result<(), String> {
    // Watching yourself can only loop (each delivery adds events to the chain
    // being watched), and a link to yourself means nothing.
    if subject == id {
        return Err("cannot link/monitor self".into());
    }
    *self_id.lock().unwrap() = Some(id);
    let first = {
        let mut subs = subs.lock().unwrap();
        let entry = subs.entry(subject).or_default();
        let first = entry.is_empty();
        entry.push(LocalSub { filter, target });
        first
    };
    if first {
        let (response_tx, response_rx) = oneshot::channel();
        let sent = theater_tx.send(TheaterCommand::SubscribeToActor {
            actor_id: subject,
            event_tx,
            response_tx: Some(response_tx),
        });
        let error = match (sent, response_rx.await) {
            (Ok(()), Ok(SubscribeReply::Subscribed)) => None,
            (Ok(()), Ok(SubscribeReply::NoSuchActor)) => Some("no such actor".to_string()),
            (Ok(()), Ok(SubscribeReply::AlreadyTerminated(cause))) => {
                Some(format!("already terminated: {cause}"))
            }
            _ => Some("runtime unavailable".to_string()),
        };
        if let Some(error) = error {
            subs.lock().unwrap().remove(&subject);
            return Err(error);
        }
    }
    Ok(())
}

/// This actor's way to watch one that is yet to be spawned. Its local entry is
/// like any other: the subject's terminal event removes it.
struct Unborn {
    id: TheaterId,
    event_tx: mpsc::Sender<(TheaterId, ChainEvent)>,
    subs: Subs,
    self_id: Arc<Mutex<Option<TheaterId>>>,
}

impl MonitorUnborn for Unborn {
    fn enter(&self, subject: TheaterId, filter: Pattern) -> mpsc::Sender<(TheaterId, ChainEvent)> {
        *self.self_id.lock().unwrap() = Some(self.id);
        self.subs
            .lock()
            .unwrap()
            .entry(subject)
            .or_default()
            .push(LocalSub {
                filter: vec![filter],
                target: Target::DeliverToWasm,
            });
        self.event_tx.clone()
    }

    fn withdraw(&self, subject: TheaterId) {
        self.subs.lock().unwrap().remove(&subject);
    }
}

/// Drop the caller's subscriptions of `target` on `subject`, unsubscribing from
/// its chain once none remain.
fn remove_subscription(
    input: &Value,
    theater_tx: &UnboundedSender<TheaterCommand>,
    event_tx: mpsc::Sender<(TheaterId, ChainEvent)>,
    subs: &Subs,
    target: Target,
) -> Result<Value, Value> {
    let subject = parse_subject(input)?;
    let now_empty = {
        let mut subs = subs.lock().unwrap();
        if let Some(entry) = subs.get_mut(&subject) {
            entry.retain(|s| s.target != target);
            if entry.is_empty() {
                subs.remove(&subject);
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    if now_empty {
        let _ = theater_tx.send(TheaterCommand::UnsubscribeFromActor {
            actor_id: subject,
            event_tx,
        });
    }
    Ok(Value::Tuple(vec![]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use theater::subscription::{any_lifecycle_event, any_termination};

    #[test]
    fn handler_name_and_interface_hashes_are_stable() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let handler = LifecycleHandler::new(tx);
        assert_eq!(handler.name(), "lifecycle");
        assert_eq!(lifecycle_interface().hash(), lifecycle_interface().hash());
    }

    /// A `Value` a byte made a 5 MiB event cost its host hundreds of megabytes.
    /// On the wire the two are the same `list<u8>`.
    #[test]
    fn an_events_data_is_one_buffer() {
        use theater::pack_bridge::encode_value;
        let id = TheaterId::generate();
        let params = event_params(id, "wasm".into(), vec![1, 2, 3]);
        let Value::Tuple(args) = &params else {
            panic!("{params:?}")
        };
        assert!(
            matches!(&args[2], Value::Bytes(b) if b == &[1, 2, 3]),
            "{params:?}"
        );
        let a_value_a_byte = Value::Tuple(vec![
            args[0].clone(),
            args[1].clone(),
            Value::List {
                elem_type: theater::pack_bridge::ValueType::U8,
                items: vec![Value::U8(1), Value::U8(2), Value::U8(3)],
            },
        ]);
        assert_eq!(
            encode_value(&params).unwrap(),
            encode_value(&a_value_a_byte).unwrap()
        );
    }

    #[test]
    fn monitor_filtered_decodes_subject_and_pattern() {
        // A valid serialized Pattern (`any_lifecycle_event`) round-trips back to
        // the same Pattern, and the subject is preserved as a string Value.
        let pattern = any_lifecycle_event();
        let input = Value::Tuple(vec![
            Value::String("actor-123".into()),
            Value::from(pattern.clone()),
        ]);
        let (subject, decoded) = parse_monitor_filtered(input).expect("valid filtered monitor");
        assert_eq!(subject, Value::String("actor-123".into()));
        assert_eq!(Value::from(decoded), Value::from(pattern));
    }

    #[test]
    fn monitor_filtered_rejects_bad_arity_subject_and_filter() {
        // Wrong tuple arity.
        assert!(parse_monitor_filtered(Value::Tuple(vec![Value::String("a".into())])).is_err());
        // Non-string subject.
        assert!(parse_monitor_filtered(Value::Tuple(vec![
            Value::U32(1),
            Value::from(any_termination()),
        ]))
        .is_err());
        // Filter value that is not a Pattern.
        assert!(parse_monitor_filtered(Value::Tuple(vec![
            Value::String("a".into()),
            Value::U8(7),
        ]))
        .is_err());
    }

    #[test]
    fn delivery_queue_drops_past_cap_but_keeps_terminals_and_counts() {
        use theater::events::lifecycle::{ActorLifecycleEvent, TerminationCause};
        use theater::events::{ChainEventData, ChainEventPayload};
        let event = |event_type: &str| {
            ChainEventData {
                event_type: event_type.to_string(),
                data: ChainEventPayload::Lifecycle(ActorLifecycleEvent::Terminated {
                    cause: TerminationCause::Stopped,
                }),
            }
            .to_chain_event(None)
        };
        let (a, b) = (TheaterId::generate(), TheaterId::generate());
        let mut q = DeliveryQueue::default();
        for _ in 0..DELIVERY_QUEUE_CAP {
            assert!(q.push(a, event("e"), false));
        }
        assert!(!q.push(a, event("e"), false));
        assert!(!q.push(a, event("e"), false));
        assert!(!q.push(b, event("e"), false));
        assert!(q.push(a, event("terminated"), true));

        // The first delivery for each subject carries its dropped count.
        assert_eq!(q.pop().map(|(s, _, n)| (s, n)), Some((a, 2)));
        for _ in 1..DELIVERY_QUEUE_CAP {
            assert_eq!(q.pop().map(|(_, _, n)| n), Some(0));
        }
        let (s, e, n) = q.pop().expect("terminal kept");
        assert_eq!((s, e.event_type.as_str(), n), (a, "terminated", 0));
        assert!(q.pop().is_none());
        assert_eq!(q.dropped.get(&b), Some(&1));
    }

    #[test]
    fn both_interfaces_parse() {
        assert_eq!(lifecycle_interface().name(), "theater:simple/lifecycle");
        assert_eq!(
            lifecycle_handlers_interface().name(),
            "theater:simple/lifecycle-handlers"
        );
    }

    /// edb7ad4d: the drainer never waits on the actor's instance. Its init
    /// holds the instance's write lock for the whole call; a drainer waiting
    /// on it left the subjects' chains (which send with back-pressure) full
    /// after 1024 events, freezing them, and through them the init.
    #[tokio::test(flavor = "current_thread")]
    async fn drains_subjects_while_its_actor_instance_is_held() {
        let (theater_tx, _theater_rx) = mpsc::unbounded_channel();
        let mut handler = LifecycleHandler::new(theater_tx);
        let subject_chain = handler.event_tx.clone();
        let (op_tx, _op_rx) = mpsc::channel(4);
        let (info_tx, _info_rx) = mpsc::channel(4);
        let (ctrl_tx, _ctrl_rx) = mpsc::channel(4);
        let instance: SharedActorInstance = Arc::new(tokio::sync::RwLock::new(None));
        let mut shutdown = theater::shutdown::ShutdownController::new();
        let (_own_chain_tx, own_chain_rx) = mpsc::channel(1);

        // the actor's init, mid-call
        let held = instance.clone().write_owned().await;
        tokio::spawn(handler.setup(
            ActorHandle::new(op_tx, info_tx, ctrl_tx),
            instance.clone(),
            shutdown.subscribe(),
            own_chain_rx,
        ));

        let event = ChainEvent {
            hash: vec![],
            parent_hash: None,
            event_type: "subject-event".into(),
            data: vec![],
        };
        let subject = TheaterId::generate();
        let sent = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            for _ in 0..3000 {
                subject_chain.send((subject, event.clone())).await.unwrap();
            }
        })
        .await;
        assert!(
            sent.is_ok(),
            "a subject's chain blocked while the watcher's instance was held"
        );
        drop(held);
    }
}
