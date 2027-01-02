//! A spawned actor gets at most what its spawner has.
//!
//! Spawns through the real `TheaterRuntime` with `parent_id` set, the way
//! `runtime.spawn` does: a host-started parent gets the host's filesystem root,
//! hosts and programs; a child's `[[handler]]` block may narrow them but not
//! widen them, and a grandchild is held to the child's narrowed set, not the
//! host's. Refusals happen before the wasm is instantiated; the actors that do
//! start are the plain `state-test` actor.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use theater::config::actor_manifest::{
    FileSystemHandlerConfig, HandlerConfig, HttpClientHandlerConfig, ManifestConfig,
    ReplayHandlerConfig,
};
use theater::config::inheritance::{HandlerInheritance, HandlerPermissionPolicy};
use theater::config::permissions::{FileSystemPermissions, HttpClientPermissions};
use theater::handler::HandlerRegistry;
use theater::id::TheaterId;
use theater::messages::{default_init_state, TheaterCommand};
use theater::utils::ResourceCache;
use theater::SpawnError;
use theater_handler_filesystem::FileSystemHandler;
use theater_handler_http_client::HttpClientHandler;
use theater_handler_loop::LoopHandler;
use theater_handler_message_server::{MessageRouter, MessageServerConfig, MessageServerHandler};
use theater_handler_podman::{PodmanHandler, PodmanHandlerConfig};
use theater_handler_process::{ProcessHandler, ProcessHandlerConfig};
use theater_handler_rpc::{RpcHandler, RpcHandlerConfig};
use theater_handler_self::{SelfHandler, SelfHostConfig};
use theater_handler_store::{StoreHandler, StoreHandlerConfig};
use theater_handler_terminal::{TerminalHandler, TerminalHandlerConfig};
use tokio::sync::{mpsc, oneshot};

const SPAWN_TIMEOUT: Duration = Duration::from_secs(10);

fn wasm() -> Vec<u8> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../test-actors/state-test/target/wasm32-unknown-unknown/release/state_test_actor.wasm"
    );
    std::fs::read(path).unwrap_or_else(|e| {
        panic!(
            "read {path}: {e}. Build it: \
             cd test-actors/state-test && cargo build --release --target wasm32-unknown-unknown"
        )
    })
}

/// The host's handlers: filesystem rooted at `root`, two hosts, two programs,
/// rpc callable and message-server reachable by children.
fn start_runtime(root: &Path) -> mpsc::UnboundedSender<TheaterCommand> {
    let (theater_tx, theater_rx) = mpsc::unbounded_channel::<TheaterCommand>();
    let tx_for_runtime = theater_tx.clone();
    let mut registry = HandlerRegistry::new();
    registry.register(SelfHandler::new(
        SelfHostConfig {},
        theater_tx.clone(),
        None,
    ));
    registry.register(FileSystemHandler::new(
        FileSystemHandlerConfig {
            path: Some(root.to_path_buf()),
            new_dir: None,
            allowed_commands: None,
        },
        None,
    ));
    registry.register(HttpClientHandler::new(HttpClientHandlerConfig {
        allowed_hosts: vec!["a.example".into(), "b.example".into()],
    }));
    registry.register(StoreHandler::new(
        StoreHandlerConfig {
            base_path: Some(root.join("store")),
            store_id: None,
        },
        None,
    ));
    registry.register(ProcessHandler::new(ProcessHandlerConfig {
        allowed_programs: Some(vec!["git".into(), "ls".into()]),
        ..Default::default()
    }));
    registry.register(RpcHandler::with_config(
        theater_tx.clone(),
        RpcHandlerConfig {
            callers: Some(vec!["children".into()]),
        },
    ));
    registry.register(MessageServerHandler::with_config(
        None,
        MessageRouter::new(),
        MessageServerConfig {
            senders: Some(vec!["children".into()]),
        },
    ));
    tokio::spawn(async move {
        let mut runtime = theater::theater_runtime::TheaterRuntime::new(
            tx_for_runtime,
            theater_rx,
            registry,
            Arc::new(ResourceCache::new()),
            theater_native::TokioSpawn,
        )
        .await
        .expect("create runtime");
        runtime.run().await
    });
    theater_tx
}

fn manifest(name: &str, handlers: Vec<HandlerConfig>) -> ManifestConfig {
    let mut all = vec![HandlerConfig::unit("self")];
    all.extend(handlers);
    ManifestConfig {
        name: name.to_string(),
        version: "0.1.0".to_string(),
        package: String::new(),
        description: None,
        long_description: None,
        initial_state: None,
        static_package: false,
        permission_policy: HandlerPermissionPolicy::default(),
        handlers: all,
    }
}

fn fs(path: PathBuf) -> HandlerConfig {
    HandlerConfig::new(
        "filesystem",
        FileSystemHandlerConfig {
            path: Some(path),
            new_dir: None,
            allowed_commands: None,
        },
    )
}

fn hosts(hosts: &[&str]) -> HandlerConfig {
    HandlerConfig::new(
        "http-client",
        HttpClientHandlerConfig {
            allowed_hosts: hosts.iter().map(|h| h.to_string()).collect(),
        },
    )
}

fn programs(programs: &[&str]) -> HandlerConfig {
    HandlerConfig::new(
        "process",
        ProcessHandlerConfig {
            allowed_programs: Some(programs.iter().map(|p| p.to_string()).collect()),
            ..Default::default()
        },
    )
}

fn store(base_path: PathBuf) -> HandlerConfig {
    HandlerConfig::new(
        "store",
        StoreHandlerConfig {
            base_path: Some(base_path),
            store_id: None,
        },
    )
}

async fn spawn(
    theater_tx: &mpsc::UnboundedSender<TheaterCommand>,
    manifest: ManifestConfig,
    parent: Option<TheaterId>,
) -> Result<TheaterId, SpawnError> {
    let (tx, rx) = oneshot::channel();
    theater_tx
        .send(TheaterCommand::SpawnActor {
            actor_id: None,
            wait: true,
            wasm_bytes: wasm(),
            name: Some(manifest.name.clone()),
            manifest: Some(manifest),
            init_state: default_init_state(),
            response_tx: tx,
            subscription_tx: None,
            parent_id: parent,
        })
        .expect("send SpawnActor");
    tokio::time::timeout(SPAWN_TIMEOUT, rx)
        .await
        .expect("spawn timed out")
        .expect("spawn channel closed")
}

/// The spawn is refused, and the error names `handler` and `key`.
async fn refused(
    theater_tx: &mpsc::UnboundedSender<TheaterCommand>,
    manifest: ManifestConfig,
    parent: TheaterId,
    handler: &str,
    key: &str,
) {
    let name = manifest.name.clone();
    match spawn(theater_tx, manifest, Some(parent)).await {
        Ok(id) => panic!("{name}: spawn should be refused, got {id}"),
        Err(e) => {
            let msg = e.to_string();
            assert!(
                msg.contains(&format!("'{handler}'")) && msg.contains(key),
                "{name}: error should name '{handler}' and {key}: {msg}"
            );
        }
    }
}

/// A host root with `sub/` inside it and `outside/` next to it.
fn dirs() -> (tempfile::TempDir, PathBuf) {
    let base = tempfile::tempdir().unwrap();
    let root = base.path().join("root");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::create_dir_all(base.path().join("outside")).unwrap();
    (base, root)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_cannot_widen_fs_store_hosts_or_programs() {
    let (base, root) = dirs();
    let tx = start_runtime(&root);
    let parent = spawn(&tx, manifest("parent", vec![]), None)
        .await
        .expect("host-started parent");

    refused(
        &tx,
        manifest("fs-root", vec![fs("/".into())]),
        parent,
        "filesystem",
        "path",
    )
    .await;
    refused(
        &tx,
        manifest("fs-sibling", vec![fs(base.path().join("outside"))]),
        parent,
        "filesystem",
        "path",
    )
    .await;
    refused(
        &tx,
        manifest("fs-dotdot", vec![fs(root.join("sub/../../outside"))]),
        parent,
        "filesystem",
        "..",
    )
    .await;
    std::os::unix::fs::symlink(base.path().join("outside"), root.join("link")).unwrap();
    refused(
        &tx,
        manifest("fs-symlink", vec![fs(root.join("link"))]),
        parent,
        "filesystem",
        "path",
    )
    .await;
    refused(
        &tx,
        manifest("store-root", vec![store("/".into())]),
        parent,
        "store",
        "base_path",
    )
    .await;
    refused(
        &tx,
        manifest("hosts", vec![hosts(&["a.example", "evil.example"])]),
        parent,
        "http-client",
        "allowed_hosts",
    )
    .await;
    refused(
        &tx,
        manifest("programs", vec![programs(&["git", "bash"])]),
        parent,
        "process",
        "allowed_programs",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn narrowing_works_and_grandchild_cannot_exceed_child() {
    let (_base, root) = dirs();
    let tx = start_runtime(&root);
    let parent = spawn(&tx, manifest("parent", vec![]), None)
        .await
        .expect("host-started parent");

    let child = spawn(
        &tx,
        manifest(
            "child",
            vec![
                fs(root.join("sub")),
                store(root.join("store/sub")),
                hosts(&["a.example"]),
                programs(&["git"]),
            ],
        ),
        Some(parent),
    )
    .await
    .expect("a child may narrow");

    // Back up to what the parent had: refused, the child no longer has it.
    refused(
        &tx,
        manifest("g-fs", vec![fs(root.clone())]),
        child,
        "filesystem",
        "path",
    )
    .await;
    refused(
        &tx,
        manifest("g-store", vec![store(root.join("store"))]),
        child,
        "store",
        "base_path",
    )
    .await;
    refused(
        &tx,
        manifest("g-hosts", vec![hosts(&["b.example"])]),
        child,
        "http-client",
        "allowed_hosts",
    )
    .await;
    refused(
        &tx,
        manifest("g-programs", vec![programs(&["ls"])]),
        child,
        "process",
        "allowed_programs",
    )
    .await;

    // Narrower still, or nothing asked (inherits the child's set): fine.
    spawn(
        &tx,
        manifest("g-narrower", vec![fs(root.join("sub/deeper")), hosts(&[])]),
        Some(child),
    )
    .await
    .expect("a grandchild may narrow further");
    spawn(&tx, manifest("g-inherits", vec![]), Some(child))
        .await
        .expect("a grandchild may inherit");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn policy_restriction_narrows_what_children_may_ask_for() {
    let (_base, root) = dirs();
    let tx = start_runtime(&root);
    let parent = spawn(&tx, manifest("parent", vec![]), None)
        .await
        .expect("host-started parent");

    // The child keeps the parent's handler config (both hosts) but its policy
    // narrows its grant to one host.
    let mut narrowed = manifest("child", vec![]);
    narrowed.permission_policy.http_client = HandlerInheritance::Restrict(HttpClientPermissions {
        allowed_methods: None,
        allowed_hosts: Some(vec!["a.example".into()]),
        max_redirects: None,
        timeout: None,
        max_response_bytes: None,
    });
    let child = spawn(&tx, narrowed, Some(parent))
        .await
        .expect("a policy may narrow");

    refused(
        &tx,
        manifest("g-hosts", vec![hosts(&["b.example"])]),
        child,
        "http-client",
        "allowed_hosts",
    )
    .await;
    spawn(
        &tx,
        manifest("g-ok", vec![hosts(&["a.example"])]),
        Some(child),
    )
    .await
    .expect("within the grant");
}

/// A policy that reads only `allowed` and writes only `write`, as the actor's
/// own root sees them.
fn fs_policy(allowed: &[&str], write: &[&str]) -> HandlerPermissionPolicy {
    let list = |l: &[&str]| Some(l.iter().map(|p| p.to_string()).collect());
    HandlerPermissionPolicy {
        file_system: HandlerInheritance::Restrict(FileSystemPermissions {
            read: true,
            write: true,
            execute: false,
            allowed_commands: None,
            new_dir: Some(true),
            allowed_paths: list(allowed),
            write_paths: list(write),
        }),
        ..Default::default()
    }
}

/// `allowed_paths` are relative to an actor's own root, so a child with another
/// root has its spawner's put in terms of that root. A spawn shows what the
/// spawner was given: a child's root must hold something its spawner may use.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allowed_paths_hold_for_children_with_their_own_root() {
    let (_base, root) = dirs();
    for dir in ["app/node/data", "app/other", "kinds", "secret/kinds"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let tx = start_runtime(&root);
    let mut restricted = manifest("parent", vec![]);
    restricted.permission_policy = fs_policy(&["/app", "/kinds"], &["/app"]);
    let parent = spawn(&tx, restricted, None).await.expect("parent");

    // Rooted inside an entry, the whole root is the child's to hand on.
    let node = spawn(
        &tx,
        manifest("node", vec![fs(root.join("app/node"))]),
        Some(parent),
    )
    .await
    .expect("a child inside an allowed path");
    spawn(
        &tx,
        manifest("g-data", vec![fs(root.join("app/node/data"))]),
        Some(node),
    )
    .await
    .expect("a grandchild inside the child's root");

    // Nothing in secret/ is the parent's, though it has a kinds/ of its own.
    refused(
        &tx,
        manifest("secret", vec![fs(root.join("secret"))]),
        parent,
        "filesystem",
        "path",
    )
    .await;
    for chain in ["secret/x.json", "x.json"] {
        let chain = root.join(chain);
        refused(
            &tx,
            manifest(
                "replay-secret",
                vec![HandlerConfig::new("replay", ReplayHandlerConfig { chain })],
            ),
            parent,
            "replay",
            "chain",
        )
        .await;
    }

    // The same root, narrowed by the child's own policy: its child can't get
    // kinds/ back, by naming the path or by asking for it in a policy.
    let mut narrowed = manifest("narrowed", vec![fs(root.clone())]);
    narrowed.permission_policy = fs_policy(&["/app/node"], &[]);
    let narrowed = spawn(&tx, narrowed, Some(parent)).await.expect("narrowed");
    let mut asks = manifest("g-asks", vec![fs(root.clone())]);
    asks.permission_policy = fs_policy(&["/app/node", "/kinds"], &["/app/node"]);
    let asks = spawn(&tx, asks, Some(narrowed)).await.expect("g-asks");
    for spawner in [narrowed, asks] {
        refused(
            &tx,
            manifest("kinds", vec![fs(root.join("kinds"))]),
            spawner,
            "filesystem",
            "path",
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_chain_must_be_one_of_the_spawners_files() {
    let (base, root) = dirs();
    let tx = start_runtime(&root);
    let parent = spawn(&tx, manifest("parent", vec![]), None)
        .await
        .expect("host-started parent");
    let replay = |chain: PathBuf| HandlerConfig::new("replay", ReplayHandlerConfig { chain });

    refused(
        &tx,
        manifest("replay-etc", vec![replay("/etc/passwd".into())]),
        parent,
        "replay",
        "chain",
    )
    .await;
    std::fs::write(base.path().join("outside/x.json"), "[]").unwrap();
    std::os::unix::fs::symlink(base.path().join("outside/x.json"), root.join("x.json")).unwrap();
    refused(
        &tx,
        manifest("replay-symlink", vec![replay(root.join("x.json"))]),
        parent,
        "replay",
        "chain",
    )
    .await;

    // A path inside the root passes the check and is then read.
    let err = spawn(
        &tx,
        manifest("replay-inside", vec![replay(root.join("sub/none.json"))]),
        Some(parent),
    )
    .await
    .expect_err("the chain file does not exist");
    assert!(
        err.to_string().contains("Failed to read replay chain file"),
        "{err}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_cannot_be_callable_by_more_than_its_spawner_allows() {
    let (_base, root) = dirs();
    let tx = start_runtime(&root);
    let parent = spawn(&tx, manifest("parent", vec![]), None)
        .await
        .expect("host-started parent");
    let callers = |c: &[&str]| {
        HandlerConfig::new(
            "rpc",
            RpcHandlerConfig {
                callers: Some(c.iter().map(|s| s.to_string()).collect()),
            },
        )
    };

    refused(
        &tx,
        manifest("rpc-any", vec![callers(&["any"])]),
        parent,
        "rpc",
        "callers",
    )
    .await;
    let child = spawn(
        &tx,
        manifest("rpc-narrow", vec![callers(&["spawner"])]),
        Some(parent),
    )
    .await
    .expect("narrowing to its spawner is allowed");
    // The child's rule is now its spawner only; its children may not name
    // "children" (the spawner's term) because the child's list lacks it.
    refused(
        &tx,
        manifest("g-rpc", vec![callers(&["children"])]),
        child,
        "rpc",
        "callers",
    )
    .await;
    spawn(&tx, manifest("g-rpc-none", vec![callers(&[])]), Some(child))
        .await
        .expect("[] is narrower than anything");
    // A bare block, as manifests enable the handler, keeps the spawner's rule.
    spawn(
        &tx,
        manifest("rpc-bare", vec![HandlerConfig::unit("rpc")]),
        Some(parent),
    )
    .await
    .expect("a block without callers is accepted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_cannot_take_messages_from_more_than_its_spawner_allows() {
    let (_base, root) = dirs();
    let tx = start_runtime(&root);
    let parent = spawn(&tx, manifest("parent", vec![]), None)
        .await
        .expect("host-started parent");
    let senders = |v: &[&str]| {
        HandlerConfig::new(
            "message-server",
            MessageServerConfig {
                senders: Some(v.iter().map(|s| s.to_string()).collect()),
            },
        )
    };

    refused(
        &tx,
        manifest("ms-any", vec![senders(&["any"])]),
        parent,
        "message-server",
        "senders",
    )
    .await;
    let child = spawn(
        &tx,
        manifest("ms-narrow", vec![senders(&["spawner"])]),
        Some(parent),
    )
    .await
    .expect("narrowing to its spawner is allowed");
    refused(
        &tx,
        manifest("g-ms", vec![senders(&["children"])]),
        child,
        "message-server",
        "senders",
    )
    .await;
    spawn(&tx, manifest("g-ms-none", vec![senders(&[])]), Some(child))
        .await
        .expect("[] is narrower than anything");
    spawn(
        &tx,
        manifest("ms-bare", vec![HandlerConfig::unit("message-server")]),
        Some(parent),
    )
    .await
    .expect("a block without senders is accepted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawner_that_is_not_running_is_refused() {
    let (_base, root) = dirs();
    let tx = start_runtime(&root);
    let err = spawn(&tx, manifest("orphan", vec![]), Some(TheaterId::generate()))
        .await
        .expect_err("no spawner, no permissions to narrow from");
    assert!(err.to_string().contains("not running"), "{err}");
}

/// `[[handler]] type = handler` with `deny = ...` and `extra` settings.
fn deny_block(handler: &str, deny: bool, extra: &[(&str, bool)]) -> HandlerConfig {
    let mut table: std::collections::BTreeMap<&str, bool> = extra.iter().copied().collect();
    table.insert("deny", deny);
    HandlerConfig::new(handler, table)
}

fn deny(handler: &str) -> HandlerConfig {
    deny_block(handler, true, &[])
}

fn names(registry: &HandlerRegistry) -> Vec<String> {
    registry
        .get_handlers()
        .iter()
        .map(|h| h.name().to_string())
        .collect()
}

/// podman, loop and terminal have no permission policy and nothing to narrow,
/// so a deny block is the only way to keep them from a child (ticket 0352).
/// Denied, the child doesn't hold them, so neither does its child, whatever
/// that one's manifest asks.
#[test]
fn a_deny_block_leaves_the_handler_out_for_the_child_and_its_children() {
    let mut host = HandlerRegistry::new();
    host.register(PodmanHandler::new(PodmanHandlerConfig {}));
    host.register(LoopHandler::new());
    host.register(TerminalHandler::new(TerminalHandlerConfig {
        raw_mode: None,
    }));

    let inherits = host.narrow_with_configs(&[], None).unwrap();
    assert_eq!(names(&inherits), ["podman", "loop", "terminal"]);

    let child = host
        .narrow_with_configs(&[deny("podman"), deny("loop"), deny("terminal")], None)
        .unwrap();
    assert!(names(&child).is_empty(), "{:?}", names(&child));

    let grandchild = child
        .narrow_with_configs(
            &[
                HandlerConfig::unit("podman"),
                HandlerConfig::unit("loop"),
                HandlerConfig::unit("terminal"),
            ],
            None,
        )
        .unwrap();
    assert!(names(&grandchild).is_empty(), "{:?}", names(&grandchild));

    // Host-started actors take deny blocks too.
    let started = host.clone_with_configs(&[deny("podman")], None);
    assert_eq!(names(&started), ["loop", "terminal"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_denied_handler_is_gone_and_an_import_of_it_is_refused() {
    let (_base, root) = dirs();
    let tx = start_runtime(&root);
    let parent = spawn(&tx, manifest("parent", vec![]), None)
        .await
        .expect("host-started parent");

    // state-test doesn't import process: denying it changes nothing it needs.
    let child = spawn(
        &tx,
        manifest("no-process", vec![deny("process")]),
        Some(parent),
    )
    .await
    .expect("a child may be denied a handler it doesn't use");
    // Its child may deny it again: the host has the type, the spawner doesn't.
    spawn(
        &tx,
        manifest("g-no-process", vec![deny("process")]),
        Some(child),
    )
    .await
    .expect("denying a type the spawner lacks is accepted");

    // A misspelt deny must not fail open.
    let err = spawn(&tx, manifest("typo", vec![deny("proces")]), Some(parent))
        .await
        .expect_err("a deny for an unknown type is refused");
    assert!(
        err.to_string().contains("no handler type 'proces'"),
        "{err}"
    );

    // It imports theater:simple/self: denied, no handler provides it.
    let mut no_self = manifest("no-self", vec![]);
    no_self.handlers = vec![deny("self")];
    let err = spawn(&tx, no_self, Some(parent))
        .await
        .expect_err("an actor that imports a denied handler doesn't start");
    assert!(err.to_string().contains("theater:simple/self"), "{err}");

    // A deny block is `deny = true` and nothing else, alone for its type.
    for (name, handlers) in [
        ("deny-false", vec![deny_block("process", false, &[])]),
        (
            "deny-extra",
            vec![deny_block("process", true, &[("inherit_env", true)])],
        ),
        ("deny-twice", vec![deny("process"), programs(&["git"])]),
    ] {
        let err = spawn(&tx, manifest(name, handlers), Some(parent))
            .await
            .expect_err("a malformed deny block is refused");
        assert!(err.to_string().contains("'process'"), "{name}: {err}");
    }
}
