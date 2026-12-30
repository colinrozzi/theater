//! An actor that connects with `tcp.connect-async` and keeps what `on-connect`
//! tells it, for `connect_async_test`.

#![no_std]

extern crate alloc;

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use packr_guest::{export, import, pack_types, GraphValue, Value, ValueType};
use theater_guest::State;

packr_guest::setup_guest!();

pack_types! {
    imports {
        theater:simple/tcp {
            connect-async: func(address: string) -> result<string, string>,
            send: func(connection-id: string, data: list<u8>) -> result<u64, string>,
        }
    }
    exports {
        theater:simple/actor.init: func(config: value) -> result<_, string>,
        theater:simple/tcp-client.on-connect: func(connection-id: string, outcome: result<_, string>) -> result<_, string>,
        // Starts a connect, and answers its id.
        theater:simple/connect-async-test.start: func(address: string) -> result<string, string>,
        // What on-connect was told, one "<id> ok" or "<id> err <why>" each.
        theater:simple/connect-async-test.outcomes: func() -> result<list<string>, string>,
        theater:simple/connect-async-test.say: func(connection-id: string, text: string) -> result<_, string>,
        // From now on, on-connect answers an error.
        theater:simple/connect-async-test.refuse: func() -> result<_, string>,
    }
}

#[import(module = "theater:simple/tcp", name = "connect-async")]
fn connect_async(address: String) -> Result<String, String>;

#[import(module = "theater:simple/tcp", name = "send")]
fn send(connection_id: String, data: Vec<u8>) -> Result<u64, String>;

#[derive(Clone, GraphValue, State)]
struct Seen {
    outcomes: Vec<String>,
    refusing: bool,
}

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

#[export(name = "theater:simple/actor.init")]
fn init(_config: Value) -> Value {
    Seen::set(Seen {
        outcomes: vec![],
        refusing: false,
    });
    done(Ok(()))
}

#[export(name = "theater:simple/tcp-client.on-connect")]
fn on_connect(connection_id: String, outcome: Value) -> Value {
    let outcome = match outcome {
        Value::Result { value: Ok(_), .. } => format!("{connection_id} ok"),
        Value::Result { value: Err(e), .. } => match *e {
            Value::String(why) => format!("{connection_id} err {why}"),
            other => format!("{connection_id} err, not a string: {other:?}"),
        },
        other => format!("{connection_id}, not a result: {other:?}"),
    };
    Seen::with_mut(|s| {
        s.outcomes.push(outcome);
        done(if s.refusing {
            Err(String::from("not wanted"))
        } else {
            Ok(())
        })
    })
}

#[export(name = "theater:simple/connect-async-test.start")]
fn start(address: String) -> Value {
    answer(ValueType::String, connect_async(address).map(Value::String))
}

#[export(name = "theater:simple/connect-async-test.outcomes")]
fn outcomes() -> Value {
    Seen::with_mut(|s| {
        answer(
            ValueType::List(Box::new(ValueType::String)),
            Ok(Value::List {
                elem_type: ValueType::String,
                items: s.outcomes.iter().cloned().map(Value::String).collect(),
            }),
        )
    })
}

#[export(name = "theater:simple/connect-async-test.say")]
fn say(connection_id: String, text: String) -> Value {
    done(send(connection_id, text.into_bytes()).map(|_| ()))
}

#[export(name = "theater:simple/connect-async-test.refuse")]
fn refuse() -> Value {
    Seen::with_mut(|s| s.refusing = true);
    done(Ok(()))
}
