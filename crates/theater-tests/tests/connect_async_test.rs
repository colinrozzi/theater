//! `tcp.connect-async` doesn't hold up the actor that calls it (t-6bf7cecab0bd).
//!
//! `connect-async-test` starts connects and keeps what `on-connect` tells it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use theater::actor::handle::ActorHandle;
use theater::actor::types::ActorError;
use theater::config::actor_manifest::ManifestConfig;
use theater::handler::HandlerRegistry;
use theater::messages::{default_init_state, TheaterCommand};
use theater::pack_bridge::Value;
use theater::utils::ResourceCache;
use theater_handler_tcp::{ClientTlsConfig, TcpHandler, TcpHandlerConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

/// Well under the connect deadline the tests set, and the default 10 s.
const SOON: Duration = Duration::from_secs(1);
const CONNECT_DEADLINE_SECS: u64 = 3;

fn wasm() -> Vec<u8> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../test-actors/connect-async-test/target/wasm32-unknown-unknown/release/connect_async_test_actor.wasm"
    );
    std::fs::read(path).unwrap_or_else(|e| {
        panic!(
            "read {path}: {e}. Build it: cd test-actors/connect-async-test && \
             cargo build --release --target wasm32-unknown-unknown"
        )
    })
}

struct Actor(ActorHandle);

async fn actor(config: TcpHandlerConfig) -> Actor {
    let mut handlers = HandlerRegistry::new();
    handlers.register(TcpHandler::new(config));
    let (theater_tx, theater_rx) = mpsc::unbounded_channel::<TheaterCommand>();
    let commands = theater_tx.clone();
    tokio::spawn(async move {
        theater::theater_runtime::TheaterRuntime::new(
            commands,
            theater_rx,
            handlers,
            Arc::new(ResourceCache::new()),
            theater_native::TokioSpawn,
        )
        .await
        .expect("create runtime")
        .run()
        .await
    });
    let (tx, rx) = oneshot::channel();
    theater_tx
        .send(TheaterCommand::SpawnActor {
            actor_id: None,
            wait: true,
            wasm_bytes: wasm(),
            name: Some("connect-async-test".to_string()),
            manifest: Some(ManifestConfig {
                name: "connect-async-test".to_string(),
                version: "0.1.0".to_string(),
                package: String::new(),
                description: None,
                long_description: None,
                initial_state: None,
                static_package: false,
                permission_policy: Default::default(),
                handlers: vec![],
            }),
            init_state: default_init_state(),
            response_tx: tx,
            subscription_tx: None,
            parent_id: None,
        })
        .expect("send SpawnActor");
    let id = rx.await.expect("spawn channel").expect("spawn");
    let (tx, rx) = oneshot::channel();
    theater_tx
        .send(TheaterCommand::GetActorHandle {
            actor_id: id,
            response_tx: tx,
        })
        .expect("send GetActorHandle");
    Actor(rx.await.expect("handle channel").expect("handle"))
}

impl Actor {
    /// Calls the actor, which must answer soon: nothing it does here waits.
    async fn call(&self, function: &str, args: &[&str]) -> Result<Value, ActorError> {
        let args = args.iter().map(|a| Value::String(a.to_string())).collect();
        timeout(
            SOON,
            self.0.call_function(
                format!("theater:simple/connect-async-test.{function}"),
                Value::Tuple(args),
            ),
        )
        .await
        .unwrap_or_else(|_| panic!("{function}: the actor is held up"))
    }

    async fn start(&self, address: &str) -> String {
        match self.call("start", &[address]).await {
            Ok(Value::String(id)) => id,
            other => panic!("connect-async to {address}: {other:?}"),
        }
    }

    async fn outcomes(&self) -> Vec<String> {
        match self.call("outcomes", &[]).await {
            Ok(Value::List { items, .. }) => items
                .into_iter()
                .map(|v| match v {
                    Value::String(s) => s,
                    other => panic!("{other:?}"),
                })
                .collect(),
            other => panic!("outcomes: {other:?}"),
        }
    }

    /// The first `n` outcomes, asked for until they're there: the actor answers
    /// all the while.
    async fn wait_for(&self, n: usize, limit: Duration) -> Vec<String> {
        let started = Instant::now();
        loop {
            let outcomes = self.outcomes().await;
            if outcomes.len() >= n {
                return outcomes;
            }
            assert!(started.elapsed() < limit, "only {outcomes:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// A loopback address that never answers: a listener that doesn't accept, its
/// backlog full, so the kernel drops each further SYN. It lasts as long as what
/// is returned with it.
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

/// Reads until the other end closes, which must be soon.
async fn closed_soon(stream: &mut TcpStream) {
    let mut rest = Vec::new();
    timeout(SOON, stream.read_to_end(&mut rest))
        .await
        .expect("the socket stays open")
        .expect("a clean close");
}

/// A connect to an address that never answers holds up nothing: the actor
/// answers its callers and connects elsewhere meanwhile, then is told.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_address_holds_up_nothing() {
    let actor = actor(TcpHandlerConfig {
        connect_timeout_secs: Some(CONNECT_DEADLINE_SECS),
        ..Default::default()
    })
    .await;
    let (address, _held) = silent().await;
    let live = TcpListener::bind("127.0.0.1:0").await.unwrap();

    let started = Instant::now();
    let silent_id = actor.start(&address).await;
    assert_eq!(actor.outcomes().await, Vec::<String>::new());

    let live_id = actor.start(&live.local_addr().unwrap().to_string()).await;
    assert_ne!(silent_id, live_id);
    assert_eq!(
        actor.wait_for(1, SOON).await,
        [format!("{live_id} ok")],
        "the live address waited for the silent one"
    );
    // Not a connection until on-connect says so.
    assert!(actor.call("say", &[&silent_id, "hello"]).await.is_err());

    let outcomes = actor
        .wait_for(2, Duration::from_secs(CONNECT_DEADLINE_SECS) + SOON)
        .await;
    assert!(started.elapsed() >= Duration::from_secs(CONNECT_DEADLINE_SECS));
    assert!(
        outcomes[1].starts_with(&format!("{silent_id} err timeout: connect to {address}")),
        "{outcomes:?}"
    );
    assert!(actor.call("say", &[&silent_id, "hello"]).await.is_err());
}

/// The id connect-async answered is the connection's, ready to use.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_address_gets_its_connection() {
    let actor = actor(TcpHandlerConfig::default()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let id = actor
        .start(&listener.local_addr().unwrap().to_string())
        .await;
    let (mut peer, _) = listener.accept().await.unwrap();
    assert_eq!(actor.wait_for(1, SOON).await, [format!("{id} ok")]);

    actor.call("say", &[&id, "hello"]).await.expect("send");
    let mut heard = [0u8; 5];
    timeout(SOON, peer.read_exact(&mut heard))
        .await
        .expect("nothing heard")
        .unwrap();
    assert_eq!(&heard, b"hello");
}

/// What can be refused without connecting is refused at once, as `connect`
/// does; a connect that fails is told to on-connect.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_is_answered_and_a_failure_is_told() {
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().to_string()
    };
    let actor = actor(TcpHandlerConfig {
        allowed_connect: Some(vec![closed.clone()]),
        ..Default::default()
    })
    .await;
    let refused = actor.call("start", &["10.0.0.1:1"]).await;
    assert!(
        matches!(&refused, Err(ActorError::Returned(why)) if why.contains("permission denied")),
        "{refused:?}"
    );

    let id = actor.start(&closed).await;
    let outcomes = actor.wait_for(1, SOON).await;
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    assert!(
        outcomes[0].starts_with(&format!("{id} err ")),
        "{outcomes:?}"
    );
}

/// An actor that answers on-connect with an error doesn't keep the connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_on_connect_refuses_is_closed() {
    let actor = actor(TcpHandlerConfig::default()).await;
    actor.call("refuse", &[]).await.expect("refuse");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let id = actor
        .start(&listener.local_addr().unwrap().to_string())
        .await;
    let (mut peer, _) = listener.accept().await.unwrap();
    closed_soon(&mut peer).await;
    assert!(actor.call("say", &[&id, "hello"]).await.is_err());
}

/// A connect still under way when its actor stops is dropped, and its socket
/// closed. Here it's in its TLS handshake, so the peer can see that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_the_actor_closes_a_connect_under_way() {
    let actor = actor(TcpHandlerConfig {
        client_tls: Some(ClientTlsConfig {
            enabled: true,
            ca_cert: None,
            skip_verify: true,
            pin_sha256: None,
            auto_handshake: true,
        }),
        ..Default::default()
    })
    .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    actor
        .start(&listener.local_addr().unwrap().to_string())
        .await;
    let (mut peer, _) = listener.accept().await.unwrap();
    // Its ClientHello, which is never answered.
    let mut first = [0u8; 1];
    peer.read_exact(&mut first).await.unwrap();
    assert_eq!(actor.outcomes().await, Vec::<String>::new());

    timeout(SOON, actor.0.shutdown())
        .await
        .expect("the connect holds up the shutdown")
        .expect("shutdown");
    closed_soon(&mut peer).await;
    let _ = peer.shutdown().await;
}
