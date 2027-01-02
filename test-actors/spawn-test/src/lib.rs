//! Spawns itself with `runtime.spawn`, and keeps what it then hears of the
//! child, for `spawn_test`. Its init does what its initial state says, so
//! the one wasm is both the spawner and every kind of child.

#![no_std]

extern crate alloc;

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use packr_guest::{export, import, pack_types, Value, ValueType};
use theater_guest::{filters, StateCell};

packr_guest::setup_guest!();

pack_types! {
    record spawn-options {
        monitor: option<value>,
        wait: bool,
    }

    variant spawn-failure {
        bad-manifest(string),
        wasm-fetch(string),
        handler-registry(string),
        wasm-invalid(string),
        interface-mismatch(string),
        missing-interface(string),
        missing-metadata(string),
        init-failed(string),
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
        theater:simple/self {
            log: func(msg: string),
        }
        theater:simple/tcp {
            connect: func(address: string) -> result<string, string>,
        }
        theater:simple/runtime {
            spawn: func(manifest: string, init-state: option<value>, wasm-bytes: option<list<u8>>, options: spawn-options) -> result<string, runtime-error>,
            kill-actor: func(id: string) -> result<_, runtime-error>,
        }
        theater:simple/rpc {
            call: func(actor-id: string, function: string, params: value, options: value) -> value,
        }
    }
    exports {
        theater:simple/actor.init: func(config: value) -> result<_, string>,
        theater:simple/actor.get-state: func() -> value,
        theater:simple/lifecycle-handlers.handle-actor-event: func(subject: string, event-type: string, data: list<u8>) -> result<_, string>,
        // Spawns a child with `mode` as its initial state, and answers its id.
        // `watch`: "none", "everything" or "end".
        theater:simple/spawn-test.spawn: func(manifest: string, mode: string, wasm: option<list<u8>>, watch: string, wait: bool) -> result<string, string>,
        theater:simple/spawn-test.kill: func(id: string) -> result<string, string>,
        // Spawns a child without waiting for it, and calls it at once.
        theater:simple/spawn-test.spawn-and-call: func(manifest: string, wasm: option<list<u8>>) -> result<string, string>,
        // How many events it has been handed, and the nth one's data.
        theater:simple/spawn-test.count: func() -> result<u32, string>,
        theater:simple/spawn-test.event: func(n: u32) -> result<list<u8>, string>,
    }
}

#[import(module = "theater:simple/self", name = "log")]
fn log(msg: String);

#[import(module = "theater:simple/tcp", name = "connect")]
fn connect(address: String) -> Result<String, String>;

#[import(module = "theater:simple/runtime", name = "spawn")]
fn spawn_raw(manifest: String, init_state: Value, wasm: Value, options: Value) -> Value;

#[import(module = "theater:simple/runtime", name = "kill-actor")]
fn kill_actor(id: String) -> Value;

#[import(module = "theater:simple/rpc", name = "call")]
fn rpc_call(id: String, function: String, params: Value, options: Value) -> Value;

static EVENTS: StateCell<Vec<Vec<u8>>> = StateCell::new();

fn answer(ok_type: ValueType, value: Result<Value, String>) -> Value {
    Value::Result {
        ok_type,
        err_type: ValueType::String,
        value: match value {
            Ok(v) => Ok(Box::new(v)),
            Err(e) => Err(Box::new(Value::String(e))),
        },
    }
}

fn done(value: Result<(), String>) -> Value {
    let unit = Value::Tuple(vec![]);
    answer(unit.infer_type(), value.map(|()| unit))
}

/// The host's answer, its error as text.
fn host_answer(value: Value) -> Value {
    let value = match value {
        Value::Result { value: Ok(v), .. } => Ok(match *v {
            Value::String(s) => Value::String(s),
            _ => Value::String(String::from("ok")),
        }),
        Value::Result { value: Err(e), .. } => Err(format!("{e:?}")),
        other => Err(format!("not a result: {other:?}")),
    };
    answer(ValueType::String, value)
}

/// "err", "connect:<address>" (waits for it), "log:<n>" (n events), or nothing.
#[export(name = "theater:simple/actor.init")]
fn init(config: Value) -> Value {
    EVENTS.set(vec![]);
    let mode = match config {
        Value::String(mode) => mode,
        Value::Tuple(mut items) if items.len() == 1 => match items.remove(0) {
            Value::String(mode) => mode,
            _ => String::new(),
        },
        _ => String::new(),
    };
    if mode == "err" {
        return done(Err(String::from("asked to err")));
    }
    if let Some(address) = mode.strip_prefix("connect:") {
        return done(connect(String::from(address)).map(|_| ()));
    }
    if let Some(bytes) = mode.strip_prefix("log:").and_then(|n| n.parse().ok()) {
        log("x".repeat(bytes));
    }
    done(Ok(()))
}

/// Traps if init hasn't run, as `count` does and a `#[derive(State)]` one would.
#[export(name = "theater:simple/actor.get-state")]
fn get_state() -> Value {
    Value::U32(EVENTS.with_mut(|events| events.len() as u32))
}

#[export(name = "theater:simple/lifecycle-handlers.handle-actor-event")]
fn handle_actor_event(_subject: String, _event_type: String, data: Vec<u8>) -> Value {
    EVENTS.with_mut(|events| events.push(data));
    done(Ok(()))
}

#[export(name = "theater:simple/spawn-test.spawn")]
fn spawn(manifest: String, mode: String, wasm: Value, watch: String, wait: bool) -> Value {
    child(manifest, mode, wasm, watch, wait)
}

fn child(manifest: String, mode: String, wasm: Value, watch: String, wait: bool) -> Value {
    let filter = match watch.as_str() {
        "everything" => Some(filters::everything()),
        "end" => Some(filters::terminations()),
        _ => None,
    };
    host_answer(spawn_raw(
        manifest,
        Value::Option {
            inner_type: ValueType::String,
            value: Some(Box::new(Value::String(mode))),
        },
        wasm,
        Value::Record {
            type_name: String::from("spawn-options"),
            fields: vec![
                (
                    String::from("monitor"),
                    Value::Option {
                        inner_type: ValueType::String,
                        value: filter.map(Box::new),
                    },
                ),
                (String::from("wait"), Value::Bool(wait)),
            ],
        },
    ))
}

#[export(name = "theater:simple/spawn-test.spawn-and-call")]
fn spawn_and_call(manifest: String, wasm: Value) -> Value {
    let spawned = child(manifest, String::new(), wasm, String::from("none"), false);
    let id = match &spawned {
        Value::Result { value: Ok(id), .. } => match id.as_ref() {
            Value::String(id) => id.clone(),
            _ => return spawned,
        },
        _ => return spawned,
    };
    host_answer(rpc_call(
        id,
        String::from("theater:simple/spawn-test.count"),
        Value::Tuple(vec![]),
        Value::Option {
            inner_type: ValueType::String,
            value: None,
        },
    ))
}

#[export(name = "theater:simple/spawn-test.kill")]
fn kill(id: String) -> Value {
    host_answer(kill_actor(id))
}

#[export(name = "theater:simple/spawn-test.count")]
fn count() -> Value {
    let n = EVENTS.with_mut(|events| events.len() as u32);
    answer(ValueType::U32, Ok(Value::U32(n)))
}

#[export(name = "theater:simple/spawn-test.event")]
fn event(n: u32) -> Value {
    let data = EVENTS.with_mut(|events| events.get(n as usize).cloned());
    answer(
        ValueType::List(Box::new(ValueType::U8)),
        data.map(Value::Bytes).ok_or(String::from("no such event")),
    )
}
