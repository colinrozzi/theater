//! `runtime.spawn-with`: a spawner that hears its child's events from the very
//! first, and isn't held by the child's init (ticket t-ffb054d601ce).
//!
//! `spawn-with-test` spawns itself, and keeps what it's handed of the child.

use std::sync::Arc;
use std::time::{Duration, Instant};

use theater::actor::handle::ActorHandle;
use theater::config::actor_manifest::{HandlerConfig, ManifestConfig};
use theater::config::inheritance::{HandlerInheritance, HandlerPermissionPolicy};
use theater::config::permissions::RuntimePermissions;
use theater::events::lifecycle::{ActorLifecycleEvent, TerminationCause};
use theater::events::wasm::WasmEventData;
use theater::events::{decode_chain_event_payload, ChainEventPayload};
use theater::handler::HandlerRegistry;
use theater::id::TheaterId;
use theater::messages::{default_init_state, TheaterCommand};
use theater::pack_bridge::{Value, ValueType};
use theater::utils::ResourceCache;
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
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../test-actors/spawn-with-test/target/wasm32-unknown-unknown/release/spawn_with_test_actor.wasm"
    );
    std::fs::read(path).unwrap_or_else(|e| {
        panic!(
            "read {path}: {e}. Build it: cd test-actors/spawn-with-test && \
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
    let (tx, rx) = mpsc::unbounded_channel::<TheaterCommand>();
    let mut registry = HandlerRegistry::new();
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
        let name = format!("theater:simple/spawn-with-test.{function}");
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
        tokio::time::sleep(Duration::from_millis(50)).await;
        for (child, handle) in spawner.others().await {
            let count = "theater:simple/spawn-with-test.count".to_string();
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
