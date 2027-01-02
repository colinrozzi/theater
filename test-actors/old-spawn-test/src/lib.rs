//! An actor built on the `runtime.spawn` there was before it took options. A
//! runtime must refuse it at setup, before anything in it runs: `spawn_test`.

#![no_std]

extern crate alloc;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use packr_guest::{export, import, pack_types, Value, ValueType};

packr_guest::setup_guest!();

pack_types! {
    variant spawn-failure {
        bad-manifest(string),
        wasm-fetch(string),
        handler-registry(string),
        wasm-invalid(string),
        interface-mismatch(string),
        missing-interface(string),
        missing-metadata(string),
        init-failed(string),
        child-panicked(string),
        child-stopped(string),
        timeout(string),
        internal(string),
    }

    variant runtime-error {
        permission-denied(string),
        runtime-unavailable,
        actor-not-found(string),
        invalid-argument(string),
        spawn-failed(spawn-failure),
        internal(string),
    }

    imports {
        theater:simple/runtime {
            spawn: func(manifest: string, init-state: option<value>, wasm-bytes: option<list<u8>>) -> result<string, runtime-error>,
        }
    }
    exports {
        theater:simple/actor.init: func(config: value) -> result<_, string>,
    }
}

#[import(module = "theater:simple/runtime", name = "spawn")]
fn spawn(manifest: String, init_state: Option<Value>, wasm: Option<Vec<u8>>) -> Value;

#[export(name = "theater:simple/actor.init")]
fn init(_config: Value) -> Value {
    spawn(String::from("child"), None, None);
    let unit = Value::Tuple(vec![]);
    Value::Result {
        ok_type: unit.infer_type(),
        err_type: ValueType::String,
        value: Ok(Box::new(unit)),
    }
}
