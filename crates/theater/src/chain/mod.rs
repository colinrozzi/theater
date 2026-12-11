//! # Event Chain System
//!
//! The `chain` module defines Theater's content-addressed event type and the
//! per-actor head-hash that keeps successive events cryptographically linked.
//!
//! Events are **not retained** by the runtime: each `ChainEvent` is hashed,
//! broadcast to subscribers, used to update the actor's head hash, and dropped.
//! Anything that wants a durable record (replay, audit, debug tail) must
//! subscribe via [`StateChain::subscribe`] or [`StateChain::add_subscriber`]
//! and persist on its own.
//!
//! ## Core Features
//!
//! * **Cryptographic linking**: events carry `parent_hash` referring to the
//!   previous event's `hash`, so a subscriber can verify the chain as it
//!   streams.
//! * **Content-addressed**: each event's hash is `H(serialize(parent_hash,
//!   event_type, data))`.
//! * **Tail-only broadcast**: subscribers see events emitted from the moment
//!   they subscribe; there is no backfill of historical events.
//!
//! ## Subscription topology
//!
//! Subscriber dispatch is **direct from the chain**, not routed through the
//! runtime command channel. This decouples event flow from the runtime's
//! control plane: a lagging subscriber cannot stall `TheaterRuntime::run()`,
//! and `theater_tx` (the control channel that carries spawn/stop/etc.) is
//! never pressured by event traffic. This is the structural fix for the
//! 2026-06-05 sentinel cutover wedge — see project notes.
//!
//! ## Delivery never blocks the writer (7b82e9a7)
//!
//! Each event is offered to each subscriber with `try_send`. A subscriber
//! whose channel is full misses events, and is told: the run of misses ends
//! with a [`ChainDelivery::Gap`] in its channel, in place, before the next
//! event it gets. An actor's terminal event is never missed: if the channel is
//! full it goes, with any open gap, on the subscription's control channel,
//! which never fills (at most a gap and a terminal per actor; past
//! [`CONTROL_CEILING`] the subscriber is evicted, since only a bug gets there).

use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::{self, Receiver, Sender, UnboundedReceiver, UnboundedSender};
use tracing::{debug, error, warn};

use crate::events::ChainEventData;
use crate::store::ContentRef;
use crate::TheaterId;

pub use theater_chain::ChainEvent;

/// What a subscriber receives: an event, or word of events it missed.
#[derive(Debug, Clone)]
pub enum ChainDelivery {
    /// An event, with the actor whose chain it is on.
    Event(TheaterId, ChainEvent),
    /// `dropped` events from `actor`'s chain were not delivered: the channel
    /// was full when they were emitted. Comes where they would have been.
    Gap { actor: TheaterId, dropped: u64 },
}

/// The most a subscription's control channel may hold. It holds at most a gap
/// and a terminal event per actor whose chain it is on, so reaching this means
/// a bug; the subscriber is then evicted and the eviction logged as an error.
pub const CONTROL_CEILING: usize = 4096;

/// The sending side of a chain subscription, registered on one or more chains
/// with [`StateChain::add_subscriber`]. Cheap to clone; clones are the same
/// subscription.
#[derive(Clone, Debug)]
pub struct ChainSubscription {
    events: Sender<ChainDelivery>,
    control: UnboundedSender<ChainDelivery>,
    control_len: Arc<AtomicUsize>,
}

impl ChainSubscription {
    /// Whether `other` is this subscription (or a clone of it).
    pub fn same_channel(&self, other: &ChainSubscription) -> bool {
        self.events.same_channel(&other.events)
    }

    /// Whether the receiver is gone.
    pub fn is_closed(&self) -> bool {
        self.events.is_closed()
    }

    /// Deliveries waiting in the event channel, not yet read.
    pub fn backlog(&self) -> usize {
        self.events.max_capacity() - self.events.capacity()
    }

    /// Put `items` on the control channel, or `false` if that would pass the
    /// ceiling or the receiver is gone.
    fn control(&self, items: Vec<ChainDelivery>) -> bool {
        let n = items.len();
        if self.control_len.fetch_add(n, Ordering::SeqCst) + n > CONTROL_CEILING {
            self.control_len.fetch_sub(n, Ordering::SeqCst);
            return false;
        }
        items.into_iter().all(|d| self.control.send(d).is_ok())
    }
}

/// The receiving side of a chain subscription.
#[derive(Debug)]
pub struct ChainReceiver {
    events: Receiver<ChainDelivery>,
    control: UnboundedReceiver<ChainDelivery>,
    control_len: Arc<AtomicUsize>,
}

impl ChainReceiver {
    /// The next delivery, gaps included; `None` once every sender is gone.
    /// The control channel (a terminal or gap that didn't fit) comes first.
    pub async fn recv_delivery(&mut self) -> Option<ChainDelivery> {
        let delivery = tokio::select! {
            biased;
            Some(d) = self.control.recv() => {
                self.control_len.fetch_sub(1, Ordering::SeqCst);
                return Some(d);
            }
            d = self.events.recv() => d,
        };
        match delivery {
            Some(d) => Some(d),
            None => {
                let d = self.control.recv().await;
                if d.is_some() {
                    self.control_len.fetch_sub(1, Ordering::SeqCst);
                }
                d
            }
        }
    }

    /// The next event already waiting, passing over gaps; `None` if there is
    /// none now. Doesn't wait.
    pub fn try_recv(&mut self) -> Option<(TheaterId, ChainEvent)> {
        loop {
            let delivery = match self.control.try_recv() {
                Ok(d) => {
                    self.control_len.fetch_sub(1, Ordering::SeqCst);
                    d
                }
                Err(_) => self.events.try_recv().ok()?,
            };
            if let ChainDelivery::Event(actor, event) = delivery {
                return Some((actor, event));
            }
        }
    }

    /// The next event, passing over gaps; `None` once every sender is gone.
    /// For a subscriber that doesn't need to know what it missed.
    pub async fn recv(&mut self) -> Option<(TheaterId, ChainEvent)> {
        loop {
            match self.recv_delivery().await? {
                ChainDelivery::Event(actor, event) => return Some((actor, event)),
                ChainDelivery::Gap { .. } => continue,
            }
        }
    }
}

/// A new chain subscription whose event channel holds `capacity` deliveries.
pub fn chain_subscription(capacity: usize) -> (ChainSubscription, ChainReceiver) {
    let (events_tx, events_rx) = mpsc::channel(capacity);
    let (control_tx, control_rx) = mpsc::unbounded_channel();
    let control_len = Arc::new(AtomicUsize::new(0));
    (
        ChainSubscription {
            events: events_tx,
            control: control_tx,
            control_len: control_len.clone(),
        },
        ChainReceiver {
            events: events_rx,
            control: control_rx,
            control_len,
        },
    )
}

/// A subscription on one chain, with the run of events it is missing.
#[derive(Debug)]
struct Subscriber {
    subscription: ChainSubscription,
    /// Events not delivered since the last one that was; reported as a gap.
    dropped: u64,
}

impl Subscriber {
    /// Offer `event` without waiting; `false` to evict the subscriber.
    fn offer(&mut self, actor: TheaterId, event: &ChainEvent, terminal: bool) -> bool {
        let events = &self.subscription.events;
        if self.dropped > 0 {
            // close the gap in place first, if it and the event both fit
            if events.capacity() < 2 {
                return self.missed(actor, event, terminal);
            }
            match events.try_send(ChainDelivery::Gap {
                actor,
                dropped: self.dropped,
            }) {
                Ok(()) => {
                    warn!(
                        actor = %actor,
                        dropped = self.dropped,
                        "a chain subscriber missed events (its channel was full)"
                    );
                    self.dropped = 0;
                }
                Err(TrySendError::Full(_)) => return self.missed(actor, event, terminal),
                Err(TrySendError::Closed(_)) => return false,
            }
        }
        match events.try_send(ChainDelivery::Event(actor, event.clone())) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => self.missed(actor, event, terminal),
            Err(TrySendError::Closed(_)) => false,
        }
    }

    /// The channel is full: count the event, or, if it is the terminal one,
    /// send it with the open gap on the control channel.
    fn missed(&mut self, actor: TheaterId, event: &ChainEvent, terminal: bool) -> bool {
        if !terminal {
            self.dropped += 1;
            return true;
        }
        let mut items = Vec::with_capacity(2);
        if self.dropped > 0 {
            items.push(ChainDelivery::Gap {
                actor,
                dropped: self.dropped,
            });
            warn!(
                actor = %actor,
                dropped = self.dropped,
                "a chain subscriber missed events (its channel was full)"
            );
            self.dropped = 0;
        }
        items.push(ChainDelivery::Event(actor, event.clone()));
        if self.subscription.control(items) {
            true
        } else {
            if !self.subscription.is_closed() {
                error!(
                    actor = %actor,
                    "a chain subscription's control channel passed its ceiling; evicting it"
                );
            }
            false
        }
    }
}

/// Per-actor chain state.
///
/// Holds the head hash and a list of direct mpsc subscribers populated via
/// [`add_subscriber`]. Events are constructed, hashed, dispatched, and
/// dropped — no retention.
///
/// ## Subscriber semantics
///
/// `add_subscriber(subscription)` registers a [`ChainSubscription`] (made
/// with [`chain_subscription`]). Each delivery carries the actor id, so one
/// subscription can multiplex many actors. Emission never waits: an event
/// that doesn't fit is missed and reported as a [`ChainDelivery::Gap`], and a
/// terminal event that doesn't fit goes on the control channel (see the module
/// docs). So a slow subscriber can stall neither the runtime command loop nor
/// the actor whose events it receives; it only misses events, knowingly.
pub struct StateChain {
    /// Hash of the most recently emitted event, or `None` if no event has been
    /// emitted yet. Used as `parent_hash` for the next event.
    current_hash: Option<Vec<u8>>,
    /// Identifier of the actor that owns this chain. Used for diagnostic logs.
    actor_id: TheaterId,
    /// Subscriptions registered via `add_subscriber`, each with the run of
    /// events it is missing. Closed ones are evicted on the next emission.
    subscribers: Vec<Subscriber>,
}

impl fmt::Debug for StateChain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StateChain")
            .field("current_hash", &self.current_hash)
            .field("actor_id", &self.actor_id)
            .field("subscribers", &self.subscribers.len())
            .finish()
    }
}

impl StateChain {
    /// Creates a new empty state chain for an actor.
    pub fn new(actor_id: TheaterId) -> Self {
        Self {
            current_hash: None,
            actor_id,
            subscribers: Vec::new(),
        }
    }

    /// Adds a new typed event to the chain.
    ///
    /// Computes the event's hash from the current head, advances the head,
    /// then offers it to each subscriber without waiting (see the type docs).
    /// Closed subscribers are evicted.
    pub async fn add_typed_event(
        &mut self,
        event_data: ChainEventData,
    ) -> Result<ChainEvent, serde_json::Error> {
        let terminal = matches!(
            event_data.data,
            crate::events::ChainEventPayload::Lifecycle(
                crate::events::lifecycle::ActorLifecycleEvent::Terminated { .. }
            )
        );
        let event = event_data.to_chain_event(self.current_hash.clone());
        self.add_event(event, terminal).await
    }

    /// Adds an event whose data is already pack-encoded (for example by
    /// [`crate::events::encode_host_function_call`], which encodes a host
    /// call without cloning its input and output). Hashing, the head and the
    /// subscribers are as for [`Self::add_typed_event`].
    pub async fn add_encoded_event(
        &mut self,
        event_type: String,
        data: Vec<u8>,
    ) -> Result<ChainEvent, serde_json::Error> {
        let event = ChainEvent {
            parent_hash: self.current_hash.clone(),
            hash: vec![],
            event_type,
            data,
        };
        self.add_event(event, false).await
    }

    async fn add_event(
        &mut self,
        mut event: ChainEvent,
        terminal: bool,
    ) -> Result<ChainEvent, serde_json::Error> {
        let serialized_event = serde_json::to_vec(&event)?;
        let content_ref = ContentRef::from_content(&serialized_event);
        let hash_bytes = hex::decode(content_ref.hash()).unwrap();
        event.hash = hash_bytes.clone();

        self.current_hash = Some(event.hash.clone());

        // Offer to each subscriber without waiting; evict the ones that are
        // closed (or whose control channel passed its ceiling).
        let actor_id = self.actor_id;
        self.subscribers.retain_mut(|subscriber| {
            let keep = subscriber.offer(actor_id, &event, terminal);
            if !keep {
                // A closed subscriber is normal — e.g. a per-connection actor that
                // has finished and dropped its chain-event receiver. Evict quietly;
                // at ERROR this floods the log (128M in prod) on routine shutdowns.
                debug!("Subscriber for actor {:?} closed; evicting", actor_id);
            }
            keep
        });

        Ok(event)
    }

    /// Returns the hash of the most recently emitted event.
    pub fn head_hash(&self) -> Option<&[u8]> {
        self.current_hash.as_deref()
    }

    /// Register a subscription.
    ///
    /// Each new event is offered to it without waiting; a subscriber that
    /// falls behind is told what it missed (see the type docs).
    ///
    /// Termination is signaled by the actor's terminal chain event
    /// (`Lifecycle(Terminated { cause })`, see
    /// [`crate::subscription::any_termination`]), followed by the channel
    /// closing — no separate error path.
    pub fn add_subscriber(&mut self, subscription: ChainSubscription) {
        self.subscribers.push(Subscriber {
            subscription,
            dropped: 0,
        });
    }

    /// Remove a previously-registered subscriber, identified by channel
    /// identity ([`ChainSubscription::same_channel`]).
    ///
    /// The supervisor-side opt-in subscription model registers a clone of
    /// the parent supervisor handler's single aggregated event sender on
    /// each subscribed child's chain. `same_channel` matches all clones
    /// that route to the same receiver, so the parent can unsubscribe from
    /// a specific child by passing its own event sender.
    ///
    /// Idempotent — returns `true` if a subscriber was removed, `false`
    /// if no matching subscriber existed. Closed senders are also evicted
    /// passively on the next emission, so calling this for a child whose
    /// chain has already torn down is harmless.
    pub fn remove_subscriber(&mut self, subscription: &ChainSubscription) -> bool {
        if let Some(index) = self
            .subscribers
            .iter()
            .position(|s| s.subscription.same_channel(subscription))
        {
            self.subscribers.swap_remove(index);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    //! 7b82e9a7: delivery never blocks the writer, and what a subscriber
    //! misses it is told.
    use super::*;
    use crate::events::lifecycle::{ActorLifecycleEvent, TerminationCause};
    use crate::events::ChainEventPayload;
    use std::time::Duration;

    async fn emit(chain: &mut StateChain, n: usize) {
        for i in 0..n {
            chain
                .add_encoded_event("e".into(), (i as u32).to_le_bytes().to_vec())
                .await
                .unwrap();
        }
    }

    async fn terminate(chain: &mut StateChain) {
        chain
            .add_typed_event(ChainEventData {
                event_type: "terminated".into(),
                data: ChainEventPayload::Lifecycle(ActorLifecycleEvent::Terminated {
                    cause: TerminationCause::Stopped,
                }),
            })
            .await
            .unwrap();
    }

    fn index(event: &ChainEvent) -> u32 {
        u32::from_le_bytes(event.data[..4].try_into().unwrap())
    }

    /// Everything the receiver has now, without waiting.
    fn drain(rx: &mut ChainReceiver) -> Vec<ChainDelivery> {
        let mut out = Vec::new();
        while let Ok(d) = rx.control.try_recv() {
            rx.control_len.fetch_sub(1, Ordering::SeqCst);
            out.push(d);
        }
        while let Ok(d) = rx.events.try_recv() {
            out.push(d);
        }
        out
    }

    /// A subscriber that never reads: the actor keeps emitting, at once.
    #[tokio::test(flavor = "current_thread")]
    async fn a_subscriber_that_never_reads_stalls_nothing() {
        let actor = TheaterId::generate();
        let mut chain = StateChain::new(actor);
        let (sub, _rx) = chain_subscription(16);
        chain.add_subscriber(sub.clone());
        tokio::time::timeout(Duration::from_secs(5), emit(&mut chain, 3000))
            .await
            .expect("emitting blocked on a subscriber that never reads");
        assert_eq!(sub.backlog(), 16);
    }

    /// After a gap the next events come in order, and the gap's count is
    /// exactly the events that weren't delivered.
    #[tokio::test(flavor = "current_thread")]
    async fn a_gap_counts_what_was_missed_and_order_resumes() {
        let actor = TheaterId::generate();
        let mut chain = StateChain::new(actor);
        let (sub, mut rx) = chain_subscription(8);
        chain.add_subscriber(sub);
        emit(&mut chain, 20).await; // 0..8 delivered, 8..20 missed
        let first = drain(&mut rx);
        assert_eq!(first.len(), 8);
        emit(&mut chain, 5).await; // the gap closes in place, then 20..25
        let after = drain(&mut rx);
        match &after[0] {
            ChainDelivery::Gap { actor: a, dropped } => {
                assert_eq!(*a, actor);
                assert_eq!(*dropped, 12);
            }
            other => panic!("expected the gap first, got {other:?}"),
        }
        let resumed: Vec<u32> = after[1..]
            .iter()
            .map(|d| match d {
                ChainDelivery::Event(_, e) => index(e),
                other => panic!("expected events, got {other:?}"),
            })
            .collect();
        assert_eq!(resumed, vec![0, 1, 2, 3, 4], "the next events, in order");
    }

    /// A terminal event is never missed: with the channel full it comes on
    /// the control channel, after the gap that preceded it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_terminal_event_arrives_even_with_the_channel_full() {
        let actor = TheaterId::generate();
        let mut chain = StateChain::new(actor);
        let (sub, mut rx) = chain_subscription(4);
        chain.add_subscriber(sub);
        emit(&mut chain, 10).await; // 4 delivered, 6 missed
        terminate(&mut chain).await;
        let got = drain(&mut rx);
        assert!(
            matches!(got[0], ChainDelivery::Gap { dropped: 6, .. }),
            "{got:?}"
        );
        assert!(
            matches!(&got[1], ChainDelivery::Event(_, e) if e.event_type == "terminated"),
            "{got:?}"
        );
        assert_eq!(got.len(), 6, "gap, terminal, and the 4 delivered");
    }

    /// One watcher of 100 chatty subjects that never reads: every subject
    /// emits freely, its control channel holds at most a gap and a terminal
    /// per subject, and it learns of every death.
    #[tokio::test(flavor = "current_thread")]
    async fn a_watcher_of_many_subjects_holds_two_per_subject_and_every_death() {
        let (sub, mut rx) = chain_subscription(32);
        let mut chains: Vec<StateChain> = (0..100)
            .map(|_| {
                let mut c = StateChain::new(TheaterId::generate());
                c.add_subscriber(sub.clone());
                c
            })
            .collect();
        tokio::time::timeout(Duration::from_secs(10), async {
            for c in chains.iter_mut() {
                emit(c, 200).await;
            }
            for c in chains.iter_mut() {
                terminate(c).await;
            }
        })
        .await
        .expect("a subject blocked on a watcher that never reads");
        assert!(rx.control_len.load(Ordering::SeqCst) <= 2 * 100);
        let deaths = drain(&mut rx)
            .iter()
            .filter(|d| matches!(d, ChainDelivery::Event(_, e) if e.event_type == "terminated"))
            .count();
        assert_eq!(deaths, 100);
    }

    /// `recv` passes over gaps; `recv_delivery` reports them.
    #[tokio::test(flavor = "current_thread")]
    async fn recv_skips_gaps_recv_delivery_reports_them() {
        let actor = TheaterId::generate();
        let mut chain = StateChain::new(actor);
        let (sub, mut rx) = chain_subscription(2);
        chain.add_subscriber(sub);
        emit(&mut chain, 4).await; // 0, 1 delivered; 2, 3 missed
        assert_eq!(index(&rx.recv().await.unwrap().1), 0);
        assert_eq!(index(&rx.recv().await.unwrap().1), 1);
        emit(&mut chain, 1).await; // gap(2), then 0 of the second batch
        assert!(matches!(
            rx.recv_delivery().await,
            Some(ChainDelivery::Gap { dropped: 2, .. })
        ));
        assert_eq!(index(&rx.recv().await.unwrap().1), 0);
    }
}
