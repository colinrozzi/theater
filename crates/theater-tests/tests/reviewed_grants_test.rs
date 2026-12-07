//! Reviewed grants (0310, `theater::config::grants`): the actor the host
//! starts with a grant table can give a child exactly the grants of that
//! child's listed manifest, even ones it doesn't hold itself; anything else
//! narrows from it as before.
//!
//! The holder has the program `ls` only, so a child asking for `git` starts
//! only if it is reviewed. Manifests are parsed from text, as the runtime
//! handler parses them, so each carries the hash of its exact bytes. The table
//! is owned by the test user and the "store" is a temp dir (CI can't make a
//! uid-0 file or write to /nix/store): `GrantTable::for_tests`.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use theater::config::actor_manifest::{HandlerConfig, ManifestConfig};
use theater::config::grants::GrantTable;
use theater::config::inheritance::HandlerPermissionPolicy;
use theater::handler::HandlerRegistry;
use theater::id::TheaterId;
use theater::messages::{default_init_state, TheaterCommand};
use theater::utils::ResourceCache;
use theater::SpawnError;
use theater_handler_process::{ProcessHandler, ProcessHandlerConfig};
use theater_handler_self::{SelfHandler, SelfHostConfig};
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

/// The host's handlers (self, and process with git and ls), and the table.
fn start_runtime(table: GrantTable) -> mpsc::UnboundedSender<TheaterCommand> {
    let (theater_tx, theater_rx) = mpsc::unbounded_channel::<TheaterCommand>();
    let tx_for_runtime = theater_tx.clone();
    let mut registry = HandlerRegistry::new();
    registry.register(SelfHandler::new(
        SelfHostConfig {},
        theater_tx.clone(),
        None,
    ));
    registry.register(ProcessHandler::new(ProcessHandlerConfig {
        allowed_programs: Some(vec!["git".into(), "ls".into()]),
        ..Default::default()
    }));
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
        runtime.set_grants(table);
        runtime.run().await
    });
    theater_tx
}

/// A manifest built in code, as a host starts its actor.
fn holder(name: &str, programs: &[&str]) -> ManifestConfig {
    ManifestConfig {
        source_sha256: None,
        name: name.to_string(),
        version: "0.1.0".to_string(),
        package: String::new(),
        description: None,
        long_description: None,
        initial_state: None,
        static_package: false,
        permission_policy: HandlerPermissionPolicy::default(),
        handlers: vec![
            HandlerConfig::unit("self"),
            HandlerConfig::new(
                "process",
                ProcessHandlerConfig {
                    allowed_programs: Some(programs.iter().map(|p| p.to_string()).collect()),
                    ..Default::default()
                },
            ),
        ],
    }
}

/// Manifest text whose package is `package`, with a process block set to
/// `process` (a TOML fragment, or empty for no block) and, when given, a
/// process permission policy restricted to `policy` (a TOML fragment).
fn text(name: &str, package: &str, process: &str, policy: Option<&str>) -> String {
    let process = if process.is_empty() {
        String::new()
    } else {
        format!("[[handler]]\ntype = \"process\"\n{process}\n")
    };
    let policy = match policy {
        Some(p) => format!(
            "\n[permission_policy.process]\ntype = \"restrict\"\n[permission_policy.process.config]\nmax_processes = 4\nmax_output_buffer = 65536\n{p}\n"
        ),
        None => String::new(),
    };
    format!(
        "name = \"{name}\"\nversion = \"0.1.0\"\npackage = \"{package}\"\n\n[[handler]]\ntype = \"self\"\n\n{process}{policy}"
    )
}

/// A reviewed manifest that may run `git`: its block and its policy say so.
fn git_child(name: &str, package: &str) -> String {
    text(
        name,
        package,
        "allowed_programs = [\"git\"]",
        Some("allowed_programs = [\"git\"]"),
    )
}

fn sha(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

async fn spawn(
    tx: &mpsc::UnboundedSender<TheaterCommand>,
    manifest: ManifestConfig,
    parent: Option<TheaterId>,
) -> Result<TheaterId, SpawnError> {
    let (resp, rx) = oneshot::channel();
    tx.send(TheaterCommand::SpawnActor {
        wasm_bytes: wasm(),
        name: Some(manifest.name.clone()),
        manifest: Some(manifest),
        init_state: default_init_state(),
        response_tx: resp,
        subscription_tx: None,
        parent_id: parent,
    })
    .expect("send SpawnActor");
    tokio::time::timeout(SPAWN_TIMEOUT, rx)
        .await
        .expect("spawn timed out")
        .expect("spawn channel closed")
}

fn parsed(text: &str) -> ManifestConfig {
    ManifestConfig::from_toml_str(text).expect("parse manifest")
}

fn refused_with(result: Result<TheaterId, SpawnError>, what: &str, words: &[&str]) {
    match result {
        Ok(id) => panic!("{what}: should be refused, got {id}"),
        Err(e) => {
            let msg = e.to_string();
            assert!(
                words.iter().all(|w| msg.contains(w)),
                "{what}: error should mention {words:?}: {msg}"
            );
        }
    }
}

/// A table at `dir/grants` listing `lines`, mode 0644, owned by the test user.
fn table_file(dir: &Path, lines: &[(&str, &str)]) -> std::path::PathBuf {
    let path = dir.join("grants");
    let body: String = lines
        .iter()
        .map(|(text, name)| format!("{}  {}\n", sha(text), name))
        .collect();
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    path
}

fn me(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().uid()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listed_manifest_gets_exactly_its_grants_and_a_changed_byte_loses_them() {
    let dir = tempfile::tempdir().unwrap();
    let store = format!("{}/", dir.path().display());
    let child = git_child("child", &format!("{store}child.wasm"));
    let path = table_file(dir.path(), &[(&child, "child")]);
    let tx = start_runtime(GrantTable::for_tests(&path, me(&path), &store));
    let root = spawn(&tx, holder("root", &["ls"]), None)
        .await
        .expect("the holder");

    // git, which root doesn't have: given, because the manifest is listed
    let reviewed = spawn(&tx, parsed(&child), Some(root))
        .await
        .expect("a listed manifest gets its grants");

    // one byte different: not listed, so narrowed from root, which lacks git
    let changed = format!("{child}\n");
    refused_with(
        spawn(&tx, parsed(&changed), Some(root)).await,
        "a changed manifest",
        &["exceeds what spawner"],
    );

    // the reviewed child's own children narrow from it: git yes, ls no
    let g = text(
        "g",
        "",
        "allowed_programs = [\"git\"]\nmax_processes = 1",
        None,
    );
    spawn(&tx, parsed(&g), Some(reviewed))
        .await
        .expect("a grandchild within the reviewed child's grants");
    let g_ls = text(
        "g-ls",
        "",
        "allowed_programs = [\"ls\"]\nmax_processes = 1",
        None,
    );
    refused_with(
        spawn(&tx, parsed(&g_ls), Some(reviewed)).await,
        "a grandchild asking for more than the reviewed child has",
        &["'process'", "allowed_programs"],
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reviewed_child_gets_nothing_it_leaves_out() {
    let dir = tempfile::tempdir().unwrap();
    let store = format!("{}/", dir.path().display());
    // a process block and policy, neither listing programs: none, not any
    let quiet = text(
        "quiet",
        &format!("{store}quiet.wasm"),
        "max_processes = 1",
        Some(""),
    );
    // programs in the block, but no process policy: no process permission at all
    let unstated = text(
        "unstated",
        &format!("{store}unstated.wasm"),
        "allowed_programs = [\"ls\"]",
        None,
    );
    let path = table_file(dir.path(), &[(&quiet, "quiet"), (&unstated, "unstated")]);
    let tx = start_runtime(GrantTable::for_tests(&path, me(&path), &store));
    let root = spawn(&tx, holder("root", &["ls", "git"]), None)
        .await
        .expect("the holder");
    let g = text(
        "g",
        "",
        "allowed_programs = [\"ls\"]\nmax_processes = 1",
        None,
    );

    let quiet = spawn(&tx, parsed(&quiet), Some(root))
        .await
        .expect("a listed manifest");
    refused_with(
        spawn(&tx, parsed(&g), Some(quiet)).await,
        "a program the reviewed child's lists left out",
        &["'process'"],
    );
    let unstated = spawn(&tx, parsed(&unstated), Some(root))
        .await
        .expect("a listed manifest");
    refused_with(
        spawn(&tx, parsed(&g), Some(unstated)).await,
        "process, which the reviewed child's policy left out",
        &["'process'", "not granted"],
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_table_applies_to_the_first_actor_the_host_starts_only() {
    let dir = tempfile::tempdir().unwrap();
    let store = format!("{}/", dir.path().display());
    let child = git_child("child", &format!("{store}child.wasm"));
    let path = table_file(dir.path(), &[(&child, "child")]);
    let tx = start_runtime(GrantTable::for_tests(&path, me(&path), &store));
    let _root = spawn(&tx, holder("root", &["ls"]), None)
        .await
        .expect("the holder");
    let other = spawn(&tx, holder("other", &["ls"]), None)
        .await
        .expect("another host actor");
    refused_with(
        spawn(&tx, parsed(&child), Some(other)).await,
        "a listed manifest spawned by an actor that doesn't hold the table",
        &["exceeds what spawner"],
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_untrusted_table_or_a_package_outside_the_store_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = format!("{}/", dir.path().display());
    let child = git_child("child", &format!("{store}child.wasm"));
    let outside = git_child("outside", "/tmp/outside.wasm");
    let path = table_file(dir.path(), &[(&child, "child"), (&outside, "outside")]);
    let uid = me(&path);

    // owned by someone else
    let tx = start_runtime(GrantTable::for_tests(&path, uid + 1, &store));
    let root = spawn(&tx, holder("root", &["ls"]), None)
        .await
        .expect("the holder");
    refused_with(
        spawn(&tx, parsed(&child), Some(root)).await,
        "a table owned by another user",
        &["owned by uid"],
    );

    // writable by its group
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o664)).unwrap();
    let tx = start_runtime(GrantTable::for_tests(&path, uid, &store));
    let root = spawn(&tx, holder("root", &["ls"]), None)
        .await
        .expect("the holder");
    refused_with(
        spawn(&tx, parsed(&child), Some(root)).await,
        "a group-writable table",
        &["writable"],
    );
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

    // a symlink to a good table
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    let tx = start_runtime(GrantTable::for_tests(&link, uid, &store));
    let root = spawn(&tx, holder("root", &["ls"]), None)
        .await
        .expect("the holder");
    refused_with(
        spawn(&tx, parsed(&child), Some(root)).await,
        "a symlinked table",
        &["not a regular file"],
    );

    // listed, but its package is outside the store
    let tx = start_runtime(GrantTable::for_tests(&path, uid, &store));
    let root = spawn(&tx, holder("root", &["ls"]), None)
        .await
        .expect("the holder");
    refused_with(
        spawn(&tx, parsed(&outside), Some(root)).await,
        "a listed manifest with a package outside the store",
        &["outside"],
    );
}
