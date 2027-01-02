//! `runtime.spawn`, and the command behind it: init comes before any other call,
//! whoever makes it; a spawner can hear its child's events from the very first,
//! and isn't held by the child's init (tickets t-ffb054d601ce and t-dec8ec).
//!
//! `spawn-test` spawns itself, and keeps what it's handed of the child.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use theater::actor::handle::ActorHandle;
use theater::actor::runtime::ActorRuntimeError;
use theater::chain::ChainEvent;
use theater::config::actor_manifest::{HandlerConfig, ManifestConfig, ReplayHandlerConfig};
use theater::config::inheritance::{HandlerInheritance, HandlerPermissionPolicy};
use theater::config::permissions::RuntimePermissions;
use theater::events::lifecycle::{ActorLifecycleEvent, TerminationCause};
use theater::events::wasm::WasmEventData;
use theater::events::{decode_chain_event_payload, ChainEventPayload};
use theater::handler::{
    Handler, HandlerContext, HandlerEventReceiver, HandlerRegistry, SharedActorInstance,
};
use theater::id::TheaterId;
use theater::messages::{default_init_state, TheaterCommand};
use theater::pack_bridge::{HostImports, Value, ValueType};
use theater::shutdown::ShutdownReceiver;
use theater::utils::ResourceCache;
use theater::SpawnError;
use theater_handler_lifecycle::LifecycleHandler;
use theater_handler_rpc::RpcHandler;
use theater_handler_runtime::{RuntimeHandler, RuntimeHostConfig};
use theater_handler_self::{SelfHandler, SelfHostConfig};
use theater_handler_tcp::{TcpHandler, TcpHandlerConfig};
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

/// For what must not wait for a child's init, which waits for a minute. Long, for a busy machine: a
/// debug build takes seconds over a 5 MiB event.
const SOON: Duration = Duration::from_secs(30);
/// How long a child's init waits for an address that never answers.
const CONNECT_DEADLINE_SECS: u64 = 60;
const INIT: &str = "theater:simple/actor.init";
const CHILD: &str = "name = \"child\"\nversion = \"0.1.0\"\npackage = \"child\"\n";

fn wasm() -> Vec<u8> {
    wasm_of("spawn-test")
}

/// The wasm of one of `test-actors/`.
fn wasm_of(actor: &str) -> Vec<u8> {
    let path = format!(
        "{}/../../test-actors/{actor}/target/wasm32-unknown-unknown/release/{}_actor.wasm",
        env!("CARGO_MANIFEST_DIR"),
        actor.replace('-', "_")
    );
    std::fs::read(&path).unwrap_or_else(|e| {
        panic!(
            "read {path}: {e}. Build it: cd test-actors/{actor} && \
             cargo build --release --target wasm32-unknown-unknown"
        )
    })
}

struct Spawner {
    id: TheaterId,
    commands: mpsc::UnboundedSender<TheaterCommand>,
    handle: ActorHandle,
    /// Where the manifest it gives each child is.
    manifest: tempfile::NamedTempFile,
}

/// A spawner with only the grant `children`, so what it may kill it spawned.
async fn spawner() -> Spawner {
    spawner_with(
        RuntimePermissions {
            children: true,
            ..Default::default()
        },
        vec![],
    )
    .await
}

async fn spawner_with(grant: RuntimePermissions, handlers: Vec<HandlerConfig>) -> Spawner {
    spawner_in(runtime(), grant, handlers).await
}

/// A runtime, by where its commands go. It ends with its last actor.
fn runtime() -> mpsc::UnboundedSender<TheaterCommand> {
    runtime_and(|_| ())
}

/// A runtime with handlers more.
fn runtime_and(more: impl FnOnce(&mut HandlerRegistry)) -> mpsc::UnboundedSender<TheaterCommand> {
    let (tx, rx) = mpsc::unbounded_channel::<TheaterCommand>();
    let mut registry = HandlerRegistry::new();
    more(&mut registry);
    // One of the logs is a line of 5 MiB, which cargo prints if the test fails,
    // and GitHub's runner hangs on.
    let quiet = SelfHandler::new(SelfHostConfig {}, tx.clone(), None).with_show_logs(false);
    registry.register(quiet);
    // Before the lifecycle handler, whose watch it uses: the order is the host's.
    registry.register(RuntimeHandler::new(RuntimeHostConfig {}, None));
    registry.register(LifecycleHandler::new(tx.clone()));
    registry.register(TcpHandler::new(TcpHandlerConfig {
        connect_timeout_secs: Some(CONNECT_DEADLINE_SECS),
        ..Default::default()
    }));
    registry.register(RpcHandler::new(tx.clone()));
    let commands = tx.clone();
    tokio::spawn(async move {
        theater::theater_runtime::TheaterRuntime::new(
            commands,
            rx,
            registry,
            Arc::new(ResourceCache::new()),
            theater_native::TokioSpawn,
        )
        .await
        .expect("create runtime")
        .run()
        .await
    });
    tx
}

async fn spawner_in(
    tx: mpsc::UnboundedSender<TheaterCommand>,
    grant: RuntimePermissions,
    handlers: Vec<HandlerConfig>,
) -> Spawner {
    let (spawn_tx, spawn_rx) = oneshot::channel();
    tx.send(TheaterCommand::SpawnActor {
        actor_id: None,
        wait: true,
        wasm_bytes: wasm(),
        name: Some("spawner".into()),
        manifest: Some(ManifestConfig {
            name: "spawner".into(),
            version: "0.1.0".into(),
            package: String::new(),
            description: None,
            long_description: None,
            initial_state: None,
            static_package: false,
            permission_policy: HandlerPermissionPolicy {
                runtime: HandlerInheritance::Restrict(grant),
                ..Default::default()
            },
            handlers,
        }),
        init_state: default_init_state(),
        response_tx: spawn_tx,
        subscription_tx: None,
        parent_id: None,
    })
    .unwrap();
    let id = spawn_rx.await.unwrap().expect("the spawner starts");
    let (handle_tx, handle_rx) = oneshot::channel();
    tx.send(TheaterCommand::GetActorHandle {
        actor_id: id,
        response_tx: handle_tx,
    })
    .unwrap();
    let manifest = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(&manifest, CHILD).unwrap();
    Spawner {
        id,
        commands: tx,
        handle: handle_rx.await.unwrap().expect("the spawner runs"),
        manifest,
    }
}

impl Spawner {
    async fn call(&self, function: &str, args: Vec<Value>) -> Result<Value, String> {
        let name = format!("theater:simple/spawn-test.{function}");
        self.handle
            .call_function(name, Value::Tuple(args))
            .await
            .map_err(|e| e.to_string())
    }

    /// A child whose init does what `mode` says: its id.
    async fn spawn(&self, mode: &str, watch: &str, wait: bool) -> Result<String, String> {
        let text = |s: &str| Value::String(s.to_string());
        let args = vec![
            text(&self.manifest.path().to_string_lossy()),
            text(mode),
            Value::Option {
                inner_type: ValueType::List(Box::new(ValueType::U8)),
                value: Some(Box::new(Value::Bytes(wasm()))),
            },
            text(watch),
            Value::Bool(wait),
        ];
        match self.call("spawn", args).await? {
            Value::String(id) => Ok(id),
            other => panic!("{other:?}"),
        }
    }

    /// The actors that run beside the spawner.
    async fn others(&self) -> Vec<(TheaterId, ActorHandle)> {
        let (response_tx, response_rx) = oneshot::channel();
        let ask = TheaterCommand::GetActors { response_tx };
        self.commands.send(ask).unwrap();
        let actors = response_rx.await.unwrap().unwrap();
        let mut others = vec![];
        for (id, ..) in actors.into_iter().filter(|(id, ..)| *id != self.id) {
            let (response_tx, response_rx) = oneshot::channel();
            let ask = TheaterCommand::GetActorHandle {
                actor_id: id,
                response_tx,
            };
            self.commands.send(ask).unwrap();
            if let Some(handle) = response_rx.await.unwrap() {
                others.push((id, handle));
            }
        }
        others
    }

    async fn kill(&self, id: &str) -> Result<Value, String> {
        self.call("kill", vec![Value::String(id.into())]).await
    }

    async fn count(&self) -> u32 {
        match timeout(SOON, self.call("count", vec![])).await {
            Ok(Ok(Value::U32(n))) => n,
            Ok(other) => panic!("{other:?}"),
            Err(_) => panic!("the spawner is held up"),
        }
    }

    /// Its nth event, once it has been handed one.
    async fn event(&self, n: u32) -> ChainEventPayload {
        let started = Instant::now();
        while self.count().await <= n {
            assert!(started.elapsed() < SOON, "no event {n}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let data = self.call("event", vec![Value::U32(n)]).await.unwrap();
        decode_chain_event_payload(&data.as_bytes().expect("bytes")).expect("a chain event")
    }

    /// Everything it is handed of a child, up to its end.
    async fn events_to_the_end(&self) -> Vec<ChainEventPayload> {
        let mut events = vec![];
        loop {
            events.push(self.event(events.len() as u32).await);
            if cause(events.last().unwrap()).is_some() {
                return events;
            }
        }
    }
}

fn cause(event: &ChainEventPayload) -> Option<&TerminationCause> {
    match event {
        ChainEventPayload::Lifecycle(ActorLifecycleEvent::Terminated { cause }) => Some(cause),
        _ => None,
    }
}

fn is_init_call(event: &ChainEventPayload) -> bool {
    matches!(event, ChainEventPayload::Wasm(WasmEventData::WasmCall { function_name, .. }) if function_name == INIT)
}

/// An address that never answers a connect: its backlog is full.
async fn silent() -> (String, impl Sized) {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = socket.listen(0).unwrap();
    let address = listener.local_addr().unwrap();
    let mut held = Vec::new();
    while let Ok(connected) = timeout(Duration::from_millis(300), TcpStream::connect(address)).await
    {
        held.push(connected.unwrap());
        assert!(held.len() < 16, "the backlog never filled");
    }
    (address.to_string(), (listener, held))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_event_is_the_call_of_init() {
    let spawner = spawner().await;
    for wait in [false, true] {
        let from = spawner.count().await;
        let id = spawner.spawn("", "everything", wait).await.unwrap();
        let first = spawner.event(from).await;
        assert!(is_init_call(&first), "{first:?}");
        let second = spawner.event(from + 1).await;
        assert!(
            matches!(&second, ChainEventPayload::Wasm(WasmEventData::WasmResult { function_name, .. }) if function_name == INIT),
            "{second:?}"
        );
        // The caller's own child, though its grant covers no other actor.
        spawner.kill(&id).await.unwrap();
        let end = spawner.event(from + 2).await;
        assert!(
            matches!(cause(&end), Some(TerminationCause::Killed)),
            "{end:?}"
        );
    }
}

/// Whoever has the id can call the child, and is served after its init. On one thread, where a task that
/// was only scheduled to call init would come second.
#[tokio::test]
async fn a_call_right_after_the_answer_comes_after_init() {
    let spawner = spawner().await;
    let args = vec![
        Value::String(spawner.manifest.path().to_string_lossy().into()),
        Value::Option {
            inner_type: ValueType::List(Box::new(ValueType::U8)),
            value: Some(Box::new(Value::Bytes(wasm()))),
        },
    ];
    let called = spawner.call("spawn-and-call", args).await;
    assert!(matches!(called, Ok(Value::String(_))), "{called:?}");
}

/// A spawner killed at any point of the call leaves no child without its init:
/// one that isn't there, or one that answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spawner_killed_meanwhile_leaves_no_child_without_init() {
    let grant = RuntimePermissions {
        children: true,
        ..Default::default()
    };
    // it keeps the runtime up
    let first = spawner().await;
    for round in 0..50 {
        let spawner = spawner_in(first.commands.clone(), grant.clone(), vec![]).await;
        let watch = if round % 2 == 0 { "everything" } else { "none" };
        let killed_late = async {
            tokio::time::sleep(Duration::from_millis(round)).await;
            let (response_tx, response_rx) = oneshot::channel();
            let kill = TheaterCommand::TerminateActor {
                actor_id: spawner.id,
                response_tx,
            };
            spawner.commands.send(kill).unwrap();
            let _ = response_rx.await;
        };
        let _ = tokio::join!(spawner.spawn("", watch, false), killed_late);
        for (child, handle) in spawner.others().await {
            let count = "theater:simple/spawn-test.count".to_string();
            let answer = timeout(SOON, handle.call_function(count, Value::Tuple(vec![]))).await;
            assert!(
                matches!(answer, Ok(Ok(_))),
                "round {round}, {child}: {answer:?}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_init_gives_the_id_its_error_then_the_end() {
    let spawner = spawner().await;
    spawner.spawn("err", "everything", false).await.unwrap();
    let events = spawner.events_to_the_end().await;
    assert_eq!(events.len(), 3, "{events:?}");
    assert!(is_init_call(&events[0]), "{events:?}");
    assert!(
        matches!(&events[1], ChainEventPayload::Wasm(WasmEventData::WasmError { function_name, message }) if function_name == INIT && message.contains("asked to err")),
        "{events:?}"
    );
    let why = format!("{:?}", cause(&events[2]));
    assert!(why.contains("asked to err"), "{why}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_init_that_waits_holds_up_nobody_and_can_be_killed() {
    let spawner = spawner().await;
    let (address, _held) = silent().await;
    let id = timeout(
        SOON,
        spawner.spawn(&format!("connect:{address}"), "everything", false),
    )
    .await
    .expect("held by the child's init")
    .unwrap();
    assert!(is_init_call(&spawner.event(0).await));
    assert_eq!(spawner.count().await, 1, "init is still waiting");

    timeout(SOON, spawner.kill(&id))
        .await
        .expect("held by the kill")
        .unwrap();
    let events = spawner.events_to_the_end().await;
    assert!(
        matches!(
            cause(events.last().unwrap()),
            Some(TerminationCause::Killed)
        ),
        "{events:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_answers_after_init() {
    let spawner = spawner().await;
    let why = spawner.spawn("err", "none", true).await.unwrap_err();
    assert!(
        why.contains("init-failed") && why.contains("asked to err"),
        "{why}"
    );
    spawner.spawn("", "none", true).await.unwrap();
    assert_eq!(spawner.count().await, 0, "no watch was asked for");
}

/// A child's large event reaches its watcher whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_5_mib_event_arrives_whole() {
    const SIZE: usize = 5 << 20;
    let spawner = spawner().await;
    spawner
        .spawn(&format!("log:{SIZE}"), "everything", false)
        .await
        .unwrap();
    // init's call, then the log it makes.
    let ChainEventPayload::HostFunction(log) = spawner.event(1).await else {
        panic!("not the log")
    };
    let Value::String(text) = &log.input else {
        panic!("not a string")
    };
    assert!(text.len() == SIZE && text.bytes().all(|b| b == b'x'));
}

/// The filter is the caller's: here, only the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_what_the_filter_matches_is_handed_over() {
    let spawner = spawner().await;
    spawner.spawn("err", "end", false).await.unwrap();
    assert_eq!(spawner.events_to_the_end().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_without_the_grant_or_a_lifecycle_handler() {
    let none = spawner_with(RuntimePermissions::default(), vec![]).await;
    let why = none.spawn("", "none", true).await.unwrap_err();
    assert!(why.contains("permission-denied"), "{why}");

    let built_ins = RuntimePermissions {
        mutate: true,
        built_in_only: true,
        ..Default::default()
    };
    let why = spawner_with(built_ins, vec![])
        .await
        .spawn("", "none", true)
        .await
        .unwrap_err();
    assert!(
        why.contains("permission-denied") && why.contains("built-in"),
        "{why}"
    );

    // Denied the lifecycle handler, it gets no watch this way either, and
    // nothing is spawned for it.
    let children = RuntimePermissions {
        children: true,
        ..Default::default()
    };
    let unwatching = spawner_with(
        children,
        vec![HandlerConfig::new(
            "lifecycle",
            std::collections::BTreeMap::from([("deny", true)]),
        )],
    )
    .await;
    let why = unwatching.spawn("", "everything", true).await.unwrap_err();
    assert!(
        why.contains("permission-denied") && why.contains("lifecycle"),
        "{why}"
    );
    unwatching.spawn("", "none", true).await.unwrap();
}

/// What a host starts: `spawn-test`, which answers when it's told to (`wait`).
fn start(
    tx: &mpsc::UnboundedSender<TheaterCommand>,
    actor_id: Option<TheaterId>,
    wasm_bytes: Vec<u8>,
    handlers: Vec<HandlerConfig>,
    init_state: Value,
    wait: bool,
) -> (
    oneshot::Receiver<Result<TheaterId, SpawnError>>,
    mpsc::Receiver<(TheaterId, ChainEvent)>,
) {
    let (response_tx, answer) = oneshot::channel();
    let (subscription_tx, events) = mpsc::channel(64);
    tx.send(TheaterCommand::SpawnActor {
        actor_id,
        wasm_bytes,
        name: Some("started".into()),
        manifest: Some(ManifestConfig {
            handlers,
            ..ManifestConfig::from_toml_str(CHILD).unwrap()
        }),
        init_state,
        wait,
        response_tx,
        subscription_tx: Some(subscription_tx),
        parent_id: None,
    })
    .unwrap();
    (answer, events)
}

fn mode(mode: &str) -> Value {
    Value::String(mode.into())
}

async fn state_of(
    tx: &mpsc::UnboundedSender<TheaterCommand>,
    actor_id: TheaterId,
) -> Result<Value, String> {
    let (response_tx, response_rx) = oneshot::channel();
    tx.send(TheaterCommand::GetActorState {
        actor_id,
        response_tx,
    })
    .unwrap();
    let state = timeout(SOON, response_rx).await.expect("no state");
    state.unwrap().map_err(|e| e.to_string())
}

/// Someone who hears of each birth, and at once asks the newborn for its state
/// or calls it, comes after its init. Before init both trap, which ends it.
async fn who_hears_of_a_birth_comes_after_init() {
    let spawner = spawner().await;
    let (births_tx, mut births) = mpsc::channel(64);
    let subscribe = TheaterCommand::SubscribeToSpawns {
        event_tx: births_tx,
    };
    spawner.commands.send(subscribe).unwrap();
    for round in 0..20 {
        let ask_state_first = round % 2 == 0;
        let watch = if round % 4 < 2 { "everything" } else { "none" };
        let stranger = async {
            let (id, ..) = timeout(SOON, births.recv()).await.unwrap().unwrap();
            let call = async {
                let (response_tx, response_rx) = oneshot::channel();
                let ask = TheaterCommand::GetActorHandle {
                    actor_id: id,
                    response_tx,
                };
                spawner.commands.send(ask).unwrap();
                let handle = response_rx.await.unwrap().expect("born, so there");
                let count = "theater:simple/spawn-test.count".to_string();
                handle
                    .call_function(count, Value::Tuple(vec![]))
                    .await
                    .map_err(|e| e.to_string())
            };
            if ask_state_first {
                let state = state_of(&spawner.commands, id).await;
                (id, state, call.await)
            } else {
                let called = call.await;
                (id, state_of(&spawner.commands, id).await, called)
            }
        };
        let (spawned, (id, state, called)) =
            tokio::join!(spawner.spawn("", watch, false), stranger);
        assert_eq!(spawned, Ok(id.to_string()), "round {round}");
        assert_eq!(state, Ok(Value::U32(0)), "round {round}");
        assert_eq!(called, Ok(Value::U32(0)), "round {round}");
        spawner.kill(&id.to_string()).await.unwrap();
    }
}

#[tokio::test]
async fn who_hears_of_a_birth_comes_after_init_on_one_thread() {
    who_hears_of_a_birth_comes_after_init().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn who_hears_of_a_birth_comes_after_init_with_1_worker() {
    who_hears_of_a_birth_comes_after_init().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn who_hears_of_a_birth_comes_after_init_with_2_workers() {
    who_hears_of_a_birth_comes_after_init().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn who_hears_of_a_birth_comes_after_init_with_8_workers() {
    who_hears_of_a_birth_comes_after_init().await
}

/// An id that an actor has is refused, and that actor goes on as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_id_thats_taken_is_refused() {
    let tx = runtime();
    let id = TheaterId::generate();
    let (answer, mut events) = start(&tx, Some(id), wasm(), vec![], mode(""), true);
    assert_eq!(answer.await.unwrap().unwrap(), id);

    let (answer, mut none) = start(&tx, Some(id), wasm(), vec![], mode(""), true);
    let refused = answer.await.unwrap();
    assert!(
        matches!(refused, Err(SpawnError::IdTaken(taken)) if taken == id),
        "{refused:?}"
    );
    assert!(none.recv().await.is_none(), "nothing was made for it");

    assert_eq!(state_of(&tx, id).await, Ok(Value::U32(0)));
    let mut seen = vec![];
    while let Ok(event) = events.try_recv() {
        seen.push(event);
    }
    assert!(seen.len() >= 2, "its chain is still its own: {seen:?}");
}

/// Ends its actor while it is set up, if the actor's manifest names it.
struct EndsItInSetup(bool);

impl Handler for EndsItInSetup {
    fn create_instance(&self, config: Option<&HandlerConfig>) -> Box<dyn Handler> {
        Box::new(EndsItInSetup(self.0 || config.is_some()))
    }
    fn setup(
        &mut self,
        actor: ActorHandle,
        _instance: SharedActorInstance,
        _shutdown: ShutdownReceiver,
        _events: HandlerEventReceiver,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> {
        if self.0 {
            // on a thread of its own: this one sleeps
            let here = tokio::runtime::Handle::current();
            std::thread::spawn(move || here.block_on(actor.shutdown()));
            // So that it has ended before its setup is done.
            std::thread::sleep(Duration::from_millis(300));
        }
        Box::pin(async { Ok(()) })
    }
    fn register_host_functions(
        &mut self,
        _imports: &mut HostImports,
        _ctx: &mut HandlerContext,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    fn name(&self) -> &str {
        "ends-it"
    }
    fn imports(&self) -> Option<Vec<String>> {
        Some(vec![])
    }
    fn exports(&self) -> Option<Vec<String>> {
        Some(vec![])
    }
}

/// Whatever a start fails by, nothing stays: no actor, no chain (or the id would
/// be taken), no sender of the watch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_start_leaves_nothing() {
    let no_chain = ReplayHandlerConfig {
        chain: "/no/such/chain.json".into(),
    };
    let broken_handler = vec![HandlerConfig::new("replay", no_chain)];
    let ends_it = vec![HandlerConfig::unit("ends-it")];
    // no list of bytes has a string in it
    let unencodable = Value::List {
        elem_type: ValueType::U8,
        items: vec![Value::String("no byte".into())],
    };
    let old_spawn = wasm_of("old-spawn-test");

    let tx = runtime_and(|handlers| handlers.register(EndsItInSetup(false)));
    // it keeps the runtime up
    let (answer, _events) = start(&tx, None, wasm(), vec![], mode(""), true);
    let first = answer.await.unwrap().unwrap();

    for (what, wasm_bytes, handlers, init_state) in [
        ("its handlers", wasm(), broken_handler, mode("")),
        ("its initial state", wasm(), vec![], unencodable),
        ("its wasm", b"no wasm".to_vec(), vec![], mode("")),
        ("the old spawn", old_spawn, vec![], mode("")),
        ("its end in setup", wasm(), ends_it, mode("")),
    ] {
        let id = TheaterId::generate();
        let (answer, mut events) = start(&tx, Some(id), wasm_bytes, handlers, init_state, false);
        let failed = timeout(SOON, answer).await.unwrap().unwrap();
        let as_expected = match what {
            "its handlers" => matches!(failed, Err(SpawnError::HandlerRegistry(_))),
            "its initial state" => matches!(failed, Err(SpawnError::InitState(_))),
            "its wasm" => matches!(
                failed,
                Err(SpawnError::Setup(
                    ActorRuntimeError::WasmInstantiationFailed { .. }
                ))
            ),
            "the old spawn" => matches!(
                failed,
                Err(SpawnError::Setup(
                    ActorRuntimeError::InterfaceHashMismatch { .. }
                ))
            ),
            _ => matches!(failed, Err(SpawnError::NotStarted(_))),
        };
        assert!(as_expected, "{what}: {failed:?}");
        let event = timeout(SOON, events.recv())
            .await
            .unwrap_or_else(|_| panic!("{what}: the watch's sender is kept"));
        assert!(event.is_none(), "{what}: {event:?}");

        // Its task may still have to report its end.
        let started = Instant::now();
        loop {
            let (answer, _events) = start(&tx, Some(id), wasm(), vec![], mode(""), true);
            match answer.await.unwrap() {
                Ok(_) => break,
                Err(SpawnError::IdTaken(_)) if started.elapsed() < SOON => {
                    tokio::time::sleep(Duration::from_millis(10)).await
                }
                other => panic!("{what}: {other:?}"),
            }
        }
        let (response_tx, response_rx) = oneshot::channel();
        tx.send(TheaterCommand::TerminateActor {
            actor_id: id,
            response_tx,
        })
        .unwrap();
        let _ = response_rx.await;
    }
    assert_eq!(state_of(&tx, first).await, Ok(Value::U32(0)));
}

/// An actor's state is asked for in its turn: after an init that waits. That
/// holds up who asks, and nobody else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_state_that_waits_for_init_doesnt_hold_the_runtime() {
    let spawner = spawner().await;
    let (address, _held) = silent().await;
    let waiting = spawner
        .spawn(&format!("connect:{address}"), "none", false)
        .await
        .unwrap();
    let (response_tx, mut state) = oneshot::channel();
    spawner
        .commands
        .send(TheaterCommand::GetActorState {
            actor_id: waiting.parse().unwrap(),
            response_tx,
        })
        .unwrap();
    timeout(SOON, spawner.spawn("", "none", true))
        .await
        .expect("the runtime is held")
        .unwrap();
    assert!(state.try_recv().is_err(), "a state before init");
    timeout(SOON, spawner.kill(&waiting))
        .await
        .expect("the runtime is held")
        .unwrap();
    assert!(timeout(SOON, state).await.unwrap().unwrap().is_err());
}

/// A package with no init has nothing to do at its start: it's started.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_actor_without_an_init_starts() {
    let tx = runtime();
    for wait in [true, false] {
        let id = TheaterId::generate();
        let no_init = wasm_of("no-init-test");
        let (answer, mut events) = start(&tx, Some(id), no_init, vec![], mode(""), wait);
        let started = answer.await.unwrap();
        assert!(started.is_ok(), "wait {wait}: {started:?}");
        // opaque, and running
        assert_eq!(state_of(&tx, id).await, Ok(Value::Tuple(vec![])));
        // its chain says it's started, as any other's
        for what in ["WasmCall", "WasmResult"] {
            let (_, event) = events.try_recv().expect("init's call and its result");
            let event = format!("{:?}", decode_chain_event_payload(&event.data));
            assert!(event.contains(what) && event.contains(INIT), "{event}");
        }
    }
}

/// The chain of a `spawn-test` that did its init in this mode, and then was
/// called so many times, in a file; with the manifest's handler that replays it.
async fn recorded(
    tx: &mpsc::UnboundedSender<TheaterCommand>,
    init_mode: &str,
    calls: usize,
) -> (tempfile::NamedTempFile, Vec<HandlerConfig>) {
    let (answer, mut events) = start(tx, None, wasm(), vec![], mode(init_mode), false);
    let id = answer.await.unwrap().unwrap();
    for _ in 0..calls {
        assert_eq!(count_of(tx, id).await, Ok(Value::U32(0)));
    }
    let mut chain = vec![];
    let mut done = 0;
    while done < 1 + calls {
        let (_, event) = timeout(SOON, events.recv()).await.unwrap().unwrap();
        let payload = decode_chain_event_payload(&event.data);
        chain.push(event);
        if matches!(
            payload,
            Some(ChainEventPayload::Wasm(
                WasmEventData::WasmResult { .. } | WasmEventData::WasmError { .. }
            ))
        ) {
            done += 1;
        }
    }
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), serde_json::to_string(&chain).unwrap()).unwrap();
    let replay = ReplayHandlerConfig {
        chain: file.path().into(),
    };
    (file, vec![HandlerConfig::new("replay", replay)])
}

/// What `count` answers who finds the actor by its id.
async fn count_of(
    tx: &mpsc::UnboundedSender<TheaterCommand>,
    actor_id: TheaterId,
) -> Result<Value, String> {
    let (response_tx, response_rx) = oneshot::channel();
    tx.send(TheaterCommand::GetActorHandle {
        actor_id,
        response_tx,
    })
    .unwrap();
    let handle = response_rx.await.unwrap().expect("it's there");
    let count = "theater:simple/spawn-test.count".to_string();
    let called = handle.call_function(count, Value::Tuple(vec![])).await;
    called.map_err(|e| e.to_string())
}

/// The calls after init are replayed after it, each once: the replay handler is
/// at work before the actor is set up.
async fn a_chain_with_calls_is_replayed() {
    let tx = runtime();
    let (answer, _events) = start(&tx, None, wasm(), vec![], mode(""), true);
    answer.await.unwrap().unwrap(); // it keeps the runtime up
    let (chain, replay) = recorded(&tx, "log:3", 3).await;
    let recorded_chain: Vec<ChainEvent> =
        serde_json::from_slice(&std::fs::read(chain.path()).unwrap()).unwrap();
    assert_eq!(recorded_chain.len(), 3 + 3 * 2, "init with a log, 3 calls");
    for round in 0..50 {
        let (answer, mut events) = start(&tx, None, wasm(), replay.clone(), mode(""), true);
        let started = answer.await.unwrap();
        assert!(started.is_ok(), "round {round}: {started:?}");
        for expected in &recorded_chain {
            let (_, event) = timeout(SOON, events.recv()).await.unwrap().unwrap();
            assert_eq!(event.hash, expected.hash, "round {round}");
        }
    }
}

#[tokio::test]
async fn a_replayed_chain_with_calls_on_one_thread() {
    a_chain_with_calls_is_replayed().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replayed_chain_with_calls_with_4_workers() {
    a_chain_with_calls_is_replayed().await
}

/// Of an actor that replays a chain, too: the recorded init comes before who
/// hears of its birth and asks for its state or calls it.
async fn who_hears_of_a_replayed_birth() {
    let tx = runtime();
    let (answer, _events) = start(&tx, None, wasm(), vec![], mode(""), true);
    answer.await.unwrap().unwrap(); // it keeps the runtime up
    let (_chain, replay) = recorded(&tx, "log:3", 3).await;
    let (births_tx, mut births) = mpsc::channel(64);
    tx.send(TheaterCommand::SubscribeToSpawns {
        event_tx: births_tx,
    })
    .unwrap();
    for round in 0..40 {
        let (answer, mut events) = start(&tx, None, wasm(), replay.clone(), mode(""), false);
        let (id, ..) = timeout(SOON, births.recv()).await.unwrap().unwrap();
        if round % 2 == 0 {
            let state = state_of(&tx, id).await;
            assert_eq!(state, Ok(Value::U32(0)), "round {round}");
        } else {
            let called = count_of(&tx, id).await;
            assert_eq!(called, Ok(Value::U32(0)), "round {round}");
        }
        assert_eq!(answer.await.unwrap().unwrap(), id);
        let (_, first) = events.try_recv().expect("init's call");
        assert!(is_init_call(
            &decode_chain_event_payload(&first.data).unwrap()
        ));
    }
}

#[tokio::test]
async fn who_hears_of_a_replayed_birth_comes_after_init_on_one_thread() {
    who_hears_of_a_replayed_birth().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn who_hears_of_a_replayed_birth_comes_after_init_with_4_workers() {
    who_hears_of_a_replayed_birth().await
}

/// `wait` is for the recorded init, which runs once, with what it was recorded
/// with.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wait_answers_after_a_replayed_init() {
    let tx = runtime();
    let (answer, _events) = start(&tx, None, wasm(), vec![], mode(""), true);
    answer.await.unwrap().unwrap(); // it keeps the runtime up

    let (chain, replay) = recorded(&tx, "log:3", 0).await;
    let recorded_chain: Vec<ChainEvent> =
        serde_json::from_slice(&std::fs::read(chain.path()).unwrap()).unwrap();
    assert_eq!(recorded_chain.len(), 3, "init's call, its log, its result");
    for _ in 0..20 {
        let (answer, mut events) = start(&tx, None, wasm(), replay.clone(), mode("err"), true);
        answer.await.unwrap().unwrap();
        for expected in &recorded_chain {
            let (_, event) = events.try_recv().expect("init is done by the answer");
            assert_eq!(event.hash, expected.hash);
        }
        // as long as a second init would take
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(events.try_recv().is_err(), "init came once");
    }

    let (_chain, replay) = recorded(&tx, "err", 0).await;
    let (answer, _events) = start(&tx, None, wasm(), replay, mode(""), true);
    let failed = answer.await.unwrap();
    assert!(matches!(failed, Err(SpawnError::Init(_))), "{failed:?}");
}
