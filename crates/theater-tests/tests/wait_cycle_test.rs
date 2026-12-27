//! A send that can never complete comes back as an error (t-0bc62974c771,
//! colin 2026-12-27).
//!
//! A full mailbox blocks its sender, and an actor that is waiting doesn't empty
//! its mailbox. So actors that wait on each other in a cycle used to hang.
//! `wait-test` runs commands that make such cycles: `ask B flood A 200` has an
//! actor wait for B's answer while B fills that actor's mailbox.

use std::sync::Arc;
use std::time::Duration;

use theater::actor::handle::ActorHandle;
use theater::config::actor_manifest::{HandlerConfig, ManifestConfig};
use theater::config::inheritance::HandlerPermissionPolicy;
use theater::handler::HandlerRegistry;
use theater::messages::{default_init_state, TheaterCommand};
use theater::pack_bridge::Value;
use theater::utils::ResourceCache;
use theater::TheaterId;
use theater_handler_message_server::{MessageRouter, MessageServerHandler};
use theater_handler_rpc::RpcHandler;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

/// Well over the time any of this takes, and under rpc's 30 s timeout, which
/// is not what should end a wait here.
const SOON: Duration = Duration::from_secs(15);

fn wasm() -> Vec<u8> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../test-actors/wait-test/target/wasm32-unknown-unknown/release/wait_test_actor.wasm"
    );
    std::fs::read(path).unwrap_or_else(|e| {
        panic!(
            "read {path}: {e}. Build it: cd test-actors/wait-test && \
             cargo build --release --target wasm32-unknown-unknown"
        )
    })
}

struct Actor {
    id: TheaterId,
    handle: ActorHandle,
}

impl Actor {
    /// Have the actor run `command`, and panic if it hangs.
    async fn run(&self, command: String) -> Result<String, String> {
        let call = self.handle.call_function(
            "theater:simple/wait-test.run".to_string(),
            Value::String(command.clone()),
        );
        match timeout(SOON, call).await {
            Err(_) => panic!("hung: {command}"),
            Ok(Ok(Value::String(answer))) => Ok(answer),
            Ok(Ok(other)) => panic!("{command}: {other:?}"),
            Ok(Err(e)) => Err(e.to_string()),
        }
    }

    /// Wait until `n` messages have arrived.
    async fn has_received(&self, n: u32) {
        let mut count = String::new();
        for _ in 0..100 {
            count = self.run("count".to_string()).await.expect("count");
            if count == n.to_string() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{n} messages should have arrived, {count} did");
    }
}

async fn actors<const N: usize>() -> [Actor; N] {
    let _ = tracing_subscriber::fmt().with_env_filter("off").try_init();
    let (theater_tx, theater_rx) = mpsc::unbounded_channel::<TheaterCommand>();
    let mut registry = HandlerRegistry::new();
    registry.register(MessageServerHandler::new(None, MessageRouter::new()));
    registry.register(RpcHandler::new(theater_tx.clone()));
    let commands = theater_tx.clone();
    tokio::spawn(async move {
        theater::theater_runtime::TheaterRuntime::new(
            commands,
            theater_rx,
            registry,
            Arc::new(ResourceCache::new()),
            theater_native::TokioSpawn,
        )
        .await
        .expect("create runtime")
        .run()
        .await
    });
    let mut actors = Vec::new();
    for _ in 0..N {
        let (tx, rx) = oneshot::channel();
        theater_tx
            .send(TheaterCommand::SpawnActor {
                wasm_bytes: wasm(),
                name: Some("wait-test".to_string()),
                manifest: Some(ManifestConfig {
                    name: "wait-test".to_string(),
                    version: "0.1.0".to_string(),
                    package: String::new(),
                    description: None,
                    long_description: None,
                    initial_state: None,
                    static_package: false,
                    permission_policy: HandlerPermissionPolicy::default(),
                    handlers: vec![
                        HandlerConfig::unit("message-server"),
                        HandlerConfig::unit("rpc"),
                    ],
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
        let handle = rx.await.expect("handle channel").expect("handle");
        actors.push(Actor { id, handle });
    }
    actors.try_into().ok().expect("N actors")
}

fn assert_deadlock(answer: Result<String, String>) -> String {
    let why = answer.expect_err("a wait that can't end must be an error");
    assert!(why.contains("deadlock"), "{why}");
    why
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_to_an_actor_waiting_for_the_senders_answer_errs() {
    let [a, b] = actors().await;
    let why = assert_deadlock(a.run(format!("ask {} flood {} 200", b.id, a.id)).await);
    // The mailbox took what it could hold first.
    assert!(why.contains("after 10"), "{why}");
    // What was sent arrives, and both actors carry on.
    let sent = why.split("after ").nth(1).unwrap();
    let sent = sent.split(':').next().unwrap().parse().unwrap();
    a.has_received(sent).await;
    assert_eq!(
        b.run(format!("flood {} 1", a.id)).await,
        Ok("sent 1".into())
    );
    a.has_received(sent + 1).await;
}

/// The ntwk sync deadlock (t-9925fd): the node is inside an rpc to the core,
/// and the core sends the node a message per event.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_to_an_actor_waiting_in_an_rpc_errs() {
    let [node, core] = actors().await;
    assert_deadlock(
        node.run(format!("call {} flood {} 200", core.id, node.id))
            .await,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_on_a_channel_to_a_waiting_actor_errs() {
    let [a, b] = actors().await;
    assert_deadlock(a.run(format!("ask {} stream {} 200", b.id, a.id)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_actors_that_fill_each_other_dont_hang() {
    let [a, b] = actors().await;
    let (to_b, to_a) = tokio::join!(
        a.run(format!("flood {} 400", b.id)),
        b.run(format!("flood {} 400", a.id)),
    );
    // Only one of them has to give way, and then the other's sends complete.
    for answer in [to_b, to_a] {
        if answer != Ok("sent 400".to_string()) {
            assert_deadlock(answer);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cycle_through_a_third_actor_errs() {
    let [a, b, c] = actors().await;
    let why = assert_deadlock(
        a.run(format!("ask {} call {} flood {} 200", b.id, c.id, a.id))
            .await,
    );
    for actor in [&a, &b, &c] {
        assert!(why.contains(&actor.id.to_string()), "{why}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_to_an_actor_waiting_for_the_requester_errs() {
    let [a, b] = actors().await;
    assert_deadlock(a.run(format!("ask {} ask {} count", b.id, a.id)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_actor_that_waits_on_itself_errs() {
    let [a] = actors().await;
    assert_deadlock(a.run(format!("flood {} 200", a.id)).await);
    assert_deadlock(a.run(format!("ask {} count", a.id)).await);
}

/// A full mailbox by itself is not an error: its sender waits for room.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_that_can_complete_still_waits() {
    let [a, b, c] = actors().await;
    // b and c both outrun a, and b's caller waits on it: no cycle.
    let (from_b, from_c) =
        tokio::join!(c.run(format!("ask {} flood {} 400", b.id, a.id)), async {
            b.run("count".to_string()).await
        });
    assert_eq!(from_b, Ok("sent 400".to_string()));
    assert_eq!(from_c, Ok("0".to_string()));
    a.has_received(400).await;
}

/// The target of a channel open can send before it answers: the router used to
/// wait for the answer, and carried no message until it came.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_from_handle_channel_open_completes() {
    let [a, b, c] = actors().await;
    a.run(format!("open {} flood {} 3", b.id, c.id))
        .await
        .expect("the channel opens");
    c.has_received(3).await;
}
