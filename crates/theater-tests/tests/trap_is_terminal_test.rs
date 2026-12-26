//! A trapped actor never runs again (t-16fae9b3fdd8, colin 2026-12-25).
//!
//! `trap-test` keeps a pair of numbers equal: that's its invariant. Its
//! `half-then-*` exports raise one, then trap before raising the other. So a
//! `bump` that answers with an unequal pair ran in a half-written instance.
//!
//! Two set-ups: [`runtime`], a whole `TheaterRuntime`, for what a caller and a
//! supervisor see; and [`alone`], one actor's task with nobody acting on its
//! reports, which holds open the moment between a trap and the teardown.

use std::sync::Arc;
use std::time::{Duration, Instant};

use theater::actor::handle::ActorHandle;
use theater::actor::runtime::ActorRuntime;
use theater::actor::store::ActorStore;
use theater::actor::types::{ActorControl, ActorError, ActorInfo};
use theater::config::actor_manifest::ManifestConfig;
use theater::config::inheritance::{HandlerInheritance, HandlerPermissionPolicy};
use theater::events::lifecycle::{ActorLifecycleEvent, TerminationCause};
use theater::events::{decode_chain_event_payload, ChainEventPayload};
use theater::handler::HandlerRegistry;
use theater::messages::{default_init_state, ActorStatus, TheaterCommand};
use theater::pack_bridge::{
    plain_host_fn, CachingPackRuntime, HostImports, PackInstance, Trapped, Value,
};
use theater::utils::ResourceCache;
use theater::{ChainEvent, StateChain, TheaterId};
use theater_handler_random::{RandomHandler, RandomHandlerConfig};
use tokio::sync::{mpsc, oneshot, RwLock};
use tokio::time::timeout;

const SOON: Duration = Duration::from_secs(2);

const TRAPS: [&str; 3] = [
    "half-then-unreachable",
    "half-then-out-of-bounds",
    "half-then-host-call",
];

fn wasm() -> Vec<u8> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../test-actors/trap-test/target/wasm32-unknown-unknown/release/trap_test_actor.wasm"
    );
    std::fs::read(path).unwrap_or_else(|e| {
        panic!(
            "read {path}: {e}. Build it: cd test-actors/trap-test && \
             cargo build --release --target wasm32-unknown-unknown"
        )
    })
}

fn handlers() -> HandlerRegistry {
    let mut registry = HandlerRegistry::new();
    registry.register(RandomHandler::new(RandomHandlerConfig::default()));
    registry
}

/// No random capability, so `half-then-host-call`'s call fails at the host.
fn manifest() -> ManifestConfig {
    ManifestConfig {
        name: "trap-test".to_string(),
        version: "0.1.0".to_string(),
        package: String::new(),
        description: None,
        long_description: None,
        initial_state: None,
        static_package: false,
        permission_policy: HandlerPermissionPolicy {
            random: HandlerInheritance::Disallow,
            ..Default::default()
        },
        handlers: vec![],
    }
}

fn name(function: &str) -> String {
    format!("theater:simple/trap-test.{function}")
}

async fn call(handle: &ActorHandle, function: &str) -> Result<Value, ActorError> {
    handle
        .call_function(name(function), Value::Tuple(vec![]))
        .await
}

struct Actor {
    id: TheaterId,
    commands: mpsc::UnboundedSender<TheaterCommand>,
    handle: ActorHandle,
    events: mpsc::Receiver<(TheaterId, ChainEvent)>,
}

/// An actor in a runtime of its own, its chain watched as a supervisor's
/// monitor watches it.
async fn runtime() -> Actor {
    let (theater_tx, theater_rx) = mpsc::unbounded_channel::<TheaterCommand>();
    let commands = theater_tx.clone();
    tokio::spawn(async move {
        theater::theater_runtime::TheaterRuntime::new(
            commands,
            theater_rx,
            handlers(),
            Arc::new(ResourceCache::new()),
            theater_native::TokioSpawn,
        )
        .await
        .expect("create runtime")
        .run()
        .await
    });
    // A runtime exits with its last actor, so another keeps it up.
    spawn(&theater_tx, None).await;
    let (event_tx, events) = mpsc::channel(1024);
    let id = spawn(&theater_tx, Some(event_tx)).await;
    Actor {
        id,
        handle: handle(&theater_tx, id).await,
        commands: theater_tx,
        events,
    }
}

async fn spawn(
    commands: &mpsc::UnboundedSender<TheaterCommand>,
    subscription_tx: Option<mpsc::Sender<(TheaterId, ChainEvent)>>,
) -> TheaterId {
    let (tx, rx) = oneshot::channel();
    commands
        .send(TheaterCommand::SpawnActor {
            wasm_bytes: wasm(),
            name: Some("trap-test".to_string()),
            manifest: Some(manifest()),
            init_state: default_init_state(),
            response_tx: tx,
            subscription_tx,
            parent_id: None,
        })
        .expect("send SpawnActor");
    rx.await.expect("spawn channel").expect("spawn")
}

async fn handle(commands: &mpsc::UnboundedSender<TheaterCommand>, id: TheaterId) -> ActorHandle {
    let (tx, rx) = oneshot::channel();
    commands
        .send(TheaterCommand::GetActorHandle {
            actor_id: id,
            response_tx: tx,
        })
        .expect("send GetActorHandle");
    rx.await.expect("handle channel").expect("handle")
}

struct Alone {
    handle: ActorHandle,
    info: mpsc::Sender<ActorInfo>,
    control: mpsc::Sender<ActorControl>,
    reports: mpsc::UnboundedReceiver<TheaterCommand>,
}

async fn alone() -> Alone {
    let (theater_tx, reports) = mpsc::unbounded_channel();
    let (operation_tx, operation_rx) = mpsc::channel(100);
    let (info, info_rx) = mpsc::channel(100);
    let (control, control_rx) = mpsc::channel(100);
    let (setup_tx, setup_rx) = oneshot::channel();
    let id = TheaterId::generate();
    let handle = ActorHandle::new(operation_tx.clone(), info.clone(), control.clone());
    tokio::spawn(ActorRuntime::start(
        id,
        "trap-test".to_string(),
        wasm(),
        Arc::new(CachingPackRuntime::new()),
        Arc::new(RwLock::new(StateChain::new(id))),
        handlers(),
        theater_tx,
        operation_rx,
        operation_tx,
        info_rx,
        info.clone(),
        control_rx,
        control.clone(),
        theater_native::TokioSpawn,
        Default::default(),
        Some(setup_tx),
    ));
    if let Err(e) = setup_rx.await.expect("setup channel") {
        panic!("setup: {e}");
    }
    Alone {
        handle,
        info,
        control,
        reports,
    }
}

impl Alone {
    async fn init(&self) {
        self.handle
            .call_function(
                "theater:simple/actor.init".to_string(),
                Value::Tuple(vec![]),
            )
            .await
            .expect("init");
    }

    async fn status(&self) -> String {
        let (response_tx, rx) = oneshot::channel();
        self.info
            .send(ActorInfo::GetStatus { response_tx })
            .await
            .expect("send GetStatus");
        rx.await.expect("status channel").expect("status")
    }

    async fn resume(&self) -> Result<(), ActorError> {
        let (response_tx, rx) = oneshot::channel();
        self.control
            .send(ActorControl::Resume { response_tx })
            .await
            .expect("send Resume");
        rx.await.expect("resume channel")
    }

    /// Whether the actor reported its failure to the runtime, which ends it.
    fn reported_failure(&mut self) -> bool {
        std::iter::from_fn(|| self.reports.try_recv().ok())
            .any(|report| matches!(report, TheaterCommand::ActorError { .. }))
    }
}

/// The caller of a handler that traps gets an error; so does every call after
/// it, at once, saying why; and whoever watches the actor is told it panicked,
/// and in what.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trap_ends_the_actor_and_everyone_hears() {
    for trap in TRAPS {
        let mut actor = runtime().await;
        assert_eq!(call(&actor.handle, "bump").await, Ok(Value::U32(1001)));

        let started = Instant::now();
        // The bumps are queued behind the trap.
        let (trapped, second, third) = tokio::join!(
            biased;
            call(&actor.handle, trap),
            call(&actor.handle, "bump"),
            call(&actor.handle, "bump"),
        );
        assert!(
            matches!(trapped, Err(ActorError::Internal(_))),
            "{trap}: {trapped:?}"
        );
        for later in [second, third] {
            assert!(
                matches!(&later, Err(ActorError::Panicked(why)) if why.contains(trap)),
                "{trap}: a call queued behind it got {later:?}"
            );
        }

        let cause = timeout(SOON, async {
            loop {
                let (_, event) = actor.events.recv().await.expect("the terminal event");
                if let Some(ChainEventPayload::Lifecycle(ActorLifecycleEvent::Terminated {
                    cause,
                })) = decode_chain_event_payload(&event.data)
                {
                    return cause;
                }
            }
        })
        .await
        .expect("no terminal event");
        assert!(
            matches!(&cause, TerminationCause::Panicked { error } if error.contains(trap)),
            "{trap}: {cause:?}"
        );
        // The chain closes when the actor is gone from the runtime.
        timeout(SOON, async { while actor.events.recv().await.is_some() {} })
            .await
            .expect("the actor's teardown hangs");
        assert!(
            started.elapsed() < SOON,
            "{trap}: {:?} to hear and be gone",
            started.elapsed()
        );
        assert!(call(&actor.handle, "bump").await.is_err());
    }
}

/// `Resume` refuses a trapped actor, and nothing else runs in it either, not
/// even `get-state`. Its caller can't find it still running.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_refuses_a_trapped_actor() {
    for trap in &TRAPS[..2] {
        let mut actor = alone().await;
        actor.init().await;
        assert_eq!(call(&actor.handle, "bump").await, Ok(Value::U32(1001)));
        assert!(call(&actor.handle, trap).await.is_err());

        assert_eq!(actor.status().await, "Failed");
        assert!(actor.reported_failure());
        let refused = |r: &ActorError| matches!(r, ActorError::Panicked(why) if why.contains(trap));
        for _ in 0..2 {
            let resumed = actor.resume().await;
            assert!(resumed.as_ref().is_err_and(refused), "{resumed:?}");
            let bumped = timeout(SOON, call(&actor.handle, "bump"))
                .await
                .expect("a call to a trapped actor hangs");
            assert!(bumped.as_ref().is_err_and(refused), "{bumped:?}");
            let state = actor.handle.get_state().await;
            assert!(state.as_ref().is_err_and(refused), "{state:?}");
        }
    }
}

/// `Resume` still does its job for an actor that was paused, and a paused one
/// can be shut down.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paused_actor_still_resumes() {
    let actor = alone().await;
    actor.init().await;
    let pause = || async {
        let (response_tx, rx) = oneshot::channel();
        actor
            .control
            .send(ActorControl::Pause { response_tx })
            .await
            .expect("send Pause");
        rx.await.expect("pause channel")
    };
    assert_eq!(pause().await, Ok(()));
    assert_eq!(actor.status().await, "Paused");
    assert_eq!(actor.resume().await, Ok(()));
    assert_eq!(call(&actor.handle, "bump").await, Ok(Value::U32(1001)));

    assert_eq!(pause().await, Ok(()));
    // Long enough for the actor's task to be waiting out the pause.
    tokio::time::sleep(Duration::from_millis(200)).await;
    timeout(SOON, actor.handle.shutdown())
        .await
        .expect("a paused actor's shutdown hangs")
        .expect("shutdown");
}

/// An answer is not a trap: err, an export that isn't there, and arguments of
/// the wrong type all go to the caller, and the actor lives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_is_an_answer_and_the_actor_lives() {
    let actor = runtime().await;
    let handle = &actor.handle;
    assert_eq!(
        call(handle, "err").await,
        Err(ActorError::Returned("asked to err".to_string()))
    );
    assert_eq!(
        call(handle, "no-such-export").await,
        Err(ActorError::FunctionNotFound(name("no-such-export")))
    );
    let mistyped = handle
        .call_function(name("takes-string"), Value::Tuple(vec![Value::U32(3)]))
        .await;
    assert!(
        matches!(&mistyped, Err(ActorError::Returned(why)) if why.contains("takes-string")),
        "{mistyped:?}"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(call(handle, "bump").await, Ok(Value::U32(1001)));
}

/// A trap in `get-state` is a trap: it ends the actor. (Before `init`, this
/// one's state cell is empty, and reading it panics.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trap_in_get_state_ends_the_actor() {
    let mut actor = alone().await;
    let state = actor.handle.get_state().await;
    assert!(matches!(state, Err(ActorError::Panicked(_))), "{state:?}");
    assert_eq!(actor.status().await, "Failed");
    assert!(actor.reported_failure());
}

/// The instance itself refuses to run after a trap, whoever holds it (handlers
/// share it with the actor's task). And each call gets its own time: one made
/// long after the last isn't stopped by the last one's deadline, which used to
/// trap `get-state` on an actor idle for longer than that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trapped_instance_runs_nothing() {
    let engine = CachingPackRuntime::new();
    let bytes = Arc::new(wasm());
    let (module, _) = engine.compile_cached(&bytes).await.expect("compile");
    let mut imports = HostImports::new();
    imports.define(
        "theater:simple/random",
        "random-u64",
        plain_host_fn(|_| async { Value::U64(4) }),
    );
    use packr_core::WasmEngine;
    let instance = engine
        .engine()
        .instantiate(&module, imports)
        .await
        .expect("instantiate");
    let (operation_tx, _operation_rx) = mpsc::channel(1);
    let (info_tx, _info_rx) = mpsc::channel(1);
    let (control_tx, _control_rx) = mpsc::channel(1);
    let (theater_tx, _theater_rx) = mpsc::unbounded_channel();
    let id = TheaterId::generate();
    let store = ActorStore::new(
        id,
        theater_tx,
        ActorHandle::new(operation_tx, info_tx, control_tx),
        Arc::new(RwLock::new(StateChain::new(id))),
    );
    let mut actor = PackInstance::new("trap-test", instance, store, bytes);
    let none = Value::Tuple(vec![]);
    actor
        .call_function_with_value("theater:simple/actor.init", none.clone())
        .await
        .expect("init");

    // An old call's deadline, passed.
    use packr_core::backend::WasmInstance;
    actor.instance.set_deadline(1);
    tokio::time::sleep(Duration::from_millis(2100)).await;
    actor
        .call_value("theater:simple/actor.get-state", &none)
        .await
        .expect("get-state on an idle actor");

    assert_eq!(actor.trapped(), None);
    let trapped = actor
        .call_function_with_value(&name(TRAPS[0]), none.clone())
        .await
        .expect_err("a trap");
    assert!(trapped.downcast_ref::<Trapped>().is_some(), "{trapped:#}");
    assert!(actor.trapped().is_some());
    for function in [name("bump"), "theater:simple/actor.get-state".to_string()] {
        let refused = actor.call_value(&function, &none).await;
        assert!(
            refused
                .as_ref()
                .is_err_and(|e| e.downcast_ref::<Trapped>().is_some()),
            "{function} ran after a trap: {refused:?}"
        );
    }
}

/// What a trapped actor leaves can be looked at after it is gone: why it died,
/// the end of its chain, and its memory, half-written as the trap left it. A
/// new one starts from init, with none of that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trapped_actor_leaves_a_post_mortem() {
    let mut actor = runtime().await;
    for _ in 0..77 {
        call(&actor.handle, "bump").await.expect("bump");
    }
    assert!(call(&actor.handle, TRAPS[0]).await.is_err());
    timeout(SOON, async { while actor.events.recv().await.is_some() {} })
        .await
        .expect("the actor's teardown hangs");

    let (response_tx, rx) = oneshot::channel();
    actor
        .commands
        .send(TheaterCommand::GetPostMortem {
            actor_id: actor.id,
            response_tx,
        })
        .expect("send GetPostMortem");
    let dead = rx.await.expect("channel").expect("a post-mortem");
    assert_eq!((dead.actor_id, dead.name.as_str()), (actor.id, "trap-test"));
    assert!(
        matches!(&dead.cause, TerminationCause::Panicked { error } if error.contains(TRAPS[0])),
        "{:?}",
        dead.cause
    );

    // 78 calls of two events each came before, so this is only the end of it.
    assert_eq!(dead.events.len(), 64);
    for pair in dead.events.windows(2) {
        assert_eq!(pair[1].parent_hash.as_ref(), Some(&pair[0].hash));
    }
    assert_eq!(dead.events[63].event_type, "terminated");

    // The pair in the actor's state, one half raised and the other not.
    let half_written = [78u32.to_le_bytes(), 77u32.to_le_bytes()].concat();
    let memory = dead.memory.expect("its memory");
    assert!(memory.windows(8).any(|bytes| bytes == half_written));

    let (response_tx, rx) = oneshot::channel();
    actor
        .commands
        .send(TheaterCommand::GetActorStatus {
            actor_id: actor.id,
            response_tx,
        })
        .expect("send GetActorStatus");
    let status = rx.await.expect("channel").expect("status");
    assert_eq!(status, ActorStatus::Stopping(dead.cause));

    let again = spawn(&actor.commands, None).await;
    let again = handle(&actor.commands, again).await;
    assert_eq!(call(&again, "bump").await, Ok(Value::U32(1001)));
}

/// Running out of time is a trap. Theater gives a call 300 s (there is no
/// fuel), so this takes five minutes:
/// `cargo test -p theater-tests --test trap_is_terminal_test -- --ignored`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "waits out the 300 s a call may take"]
async fn a_runaway_handler_traps_at_its_deadline() {
    let mut actor = alone().await;
    actor.init().await;
    let started = Instant::now();
    assert!(call(&actor.handle, "half-then-spin").await.is_err());
    assert!(started.elapsed() > Duration::from_secs(290));
    assert!(actor.reported_failure());
    assert!(actor.resume().await.is_err());
}
