//! 0324: the host decodes a guest's export result with packr's CGRF decoder
//! (`call_function_with_value` -> `packr_core::call_with_value`), so a crafted
//! result must be refused, not expanded. Forty tuples each holding the one
//! before twice describe 2^40 values: before pack #138 the host cloned its way
//! toward them (and, where memory isn't overcommitted, aborted). The guest here
//! is a few lines of WAT whose export answers that graph from a data segment.

use std::sync::Arc;
use std::time::Duration;

use theater::actor::handle::ActorHandle;
use theater::actor::store::ActorStore;
use theater::chain::StateChain;
use theater::id::TheaterId;
use theater::messages::TheaterCommand;
use theater::pack_bridge::{CachingPackRuntime, HostImports, PackInstance, Value, WasmEngine};
use tokio::sync::mpsc;
use tokio::sync::RwLock as SyncRwLock;

/// CGRF v3: node 0 a string, node i a tuple holding node i-1 twice.
fn doubling_dag(levels: u32) -> Vec<u8> {
    let mut nodes: Vec<(u8, Vec<u8>)> =
        vec![(0x06, [1u32.to_le_bytes().to_vec(), b"x".to_vec()].concat())];
    for i in 1..=levels {
        let payload = [2u32, i - 1, i - 1]
            .iter()
            .flat_map(|x| x.to_le_bytes())
            .collect();
        nodes.push((0x0B, payload));
    }
    let mut b = b"CGRF".to_vec();
    b.extend_from_slice(&3u16.to_le_bytes());
    b.extend_from_slice(&0u16.to_le_bytes());
    b.extend_from_slice(&(nodes.len() as u32).to_le_bytes());
    b.extend_from_slice(&levels.to_le_bytes());
    for (kind, payload) in nodes {
        b.extend_from_slice(&[kind, 0, 0, 0]);
        b.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        b.extend_from_slice(&payload);
    }
    b
}

/// A guest whose export `answer` puts `result` (at 1024) in its result slots.
fn guest(result: &[u8]) -> Vec<u8> {
    let data: String = result.iter().map(|b| format!("\\{b:02x}")).collect();
    let text = format!(
        r#"(module
  (memory (export "memory") 1)
  (data (i32.const 1024) "{data}")
  (func (export "answer") (param $in i32) (param $len i32) (param $out_ptr i32) (param $out_len i32) (result i32)
    local.get $out_ptr
    i32.const 1024
    i32.store
    local.get $out_len
    i32.const {len}
    i32.store
    i32.const 0))"#,
        len = result.len()
    );
    wat::parse_str(text).expect("the test guest's WAT")
}

async fn instance(wasm: Vec<u8>) -> PackInstance {
    let runtime = CachingPackRuntime::new();
    let actor_id = TheaterId::generate();
    let (theater_tx, _theater_rx) = mpsc::unbounded_channel::<TheaterCommand>();
    let (operation_tx, _operation_rx) = mpsc::channel(10);
    let (info_tx, _info_rx) = mpsc::channel(10);
    let (control_tx, _control_rx) = mpsc::channel(10);
    let chain = Arc::new(SyncRwLock::new(StateChain::new(actor_id)));
    let actor_handle = ActorHandle::new(operation_tx, info_tx, control_tx);
    let store = ActorStore::new(actor_id, theater_tx, actor_handle, chain);
    let wasm = Arc::new(wasm);
    let (module, _) = runtime.compile_cached(&wasm).await.expect("compile");
    let inst = runtime
        .engine()
        .instantiate(&module, HostImports::new())
        .await
        .expect("instantiate");
    PackInstance::new("guest-result-bounds", inst, store, wasm)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guest_result_that_shares_nodes_is_refused_without_expanding() {
    // the same guest answering a 2-level graph that shares no node decodes fine
    let tree = {
        let mut b = b"CGRF".to_vec();
        b.extend_from_slice(&3u16.to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&[0x02, 0, 0, 0]);
        b.extend_from_slice(&4u32.to_le_bytes());
        b.extend_from_slice(&7i32.to_le_bytes());
        b
    };
    let mut ok = instance(guest(&tree)).await;
    let v = ok
        .call_value("answer", &Value::Tuple(vec![]))
        .await
        .expect("a plain result decodes");
    assert_eq!(v, Value::S32(7));

    // the doubling DAG: refused, and quickly (no 2^40 clones)
    let mut evil = instance(guest(&doubling_dag(40))).await;
    let t0 = std::time::Instant::now();
    let r = tokio::time::timeout(
        Duration::from_secs(10),
        evil.call_value("answer", &Value::Tuple(vec![])),
    )
    .await
    .expect("decoding a crafted result must return, not expand");
    assert!(
        r.is_err(),
        "a result that shares nodes must be refused: {r:?}"
    );
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "took {:?}",
        t0.elapsed()
    );
}
