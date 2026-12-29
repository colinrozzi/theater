//! An actor that waits on other actors, as it is told to.
//!
//! It runs a command, given as text by a request, an rpc or a channel open, and
//! answers with the command's result. A command may hand the rest of itself to
//! another actor, so a test can write a wait cycle down in one line:
//! `ask B flood A 200` has this actor wait for B's answer while B fills this
//! actor's mailbox.
//!
//! - `count`: how many one-way messages have arrived
//! - `flood <actor> <n>`: send it `n` one-way messages
//! - `ask <actor> <command>`: request, and wait for the answer
//! - `call <actor> <command>`: the same by rpc
//! - `open <actor> <command>`: open a channel; the other side runs the command
//!   before it accepts
//! - `stream <actor> <n>`: open a channel (running `count`), and send `n`
//!   messages on it

#![no_std]

extern crate alloc;

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use packr_guest::{export, import, pack_types, GraphValue, Value, ValueType};
use theater_guest::State;

packr_guest::setup_guest!();

pack_types! {
    imports {
        theater:simple/message-server-host {
            register: func() -> result<_, string>,
            send: func(address: string, msg: list<u8>) -> result<_, string>,
            request: func(address: string, msg: list<u8>) -> result<list<u8>, string>,
            open-channel: func(address: string, initial-msg: list<u8>) -> result<string, string>,
            send-on-channel: func(channel-id: string, msg: list<u8>) -> result<_, string>,
        }
        theater:simple/rpc {
            call: func(actor-id: string, function: string, params: value, options: value) -> value,
        }
    }
    exports {
        theater:simple/actor.init: func(config: value) -> result<_, string>,
        theater:simple/actor.get-state: func() -> value,
        theater:simple/wait-test.run: func(command: string) -> result<string, string>,
        theater:simple/message-server-client.handle-send: func(message: list<u8>) -> result<_, string>,
        theater:simple/message-server-client.handle-request: func(request-id: string, message: list<u8>) -> result<option<list<u8>>, string>,
        theater:simple/message-server-client.handle-channel-open: func(channel-id: string, message: list<u8>) -> result<value, string>,
        theater:simple/message-server-client.handle-channel-message: func(channel-id: string, message: list<u8>) -> result<_, string>,
        theater:simple/message-server-client.handle-channel-close: func(channel-id: string) -> result<_, string>,
    }
}

#[import(module = "theater:simple/message-server-host", name = "register")]
fn register() -> Result<(), String>;

#[import(module = "theater:simple/message-server-host", name = "send")]
fn send(address: String, msg: Vec<u8>) -> Result<(), String>;

#[import(module = "theater:simple/message-server-host", name = "request")]
fn request(address: String, msg: Vec<u8>) -> Result<Vec<u8>, String>;

#[import(module = "theater:simple/message-server-host", name = "open-channel")]
fn open_channel(address: String, initial_msg: Vec<u8>) -> Result<String, String>;

#[import(module = "theater:simple/message-server-host", name = "send-on-channel")]
fn send_on_channel(channel_id: String, msg: Vec<u8>) -> Result<(), String>;

#[import(module = "theater:simple/rpc", name = "call")]
fn rpc_call(actor_id: String, function: String, params: Value, options: Value) -> Value;

#[derive(Clone, GraphValue, State)]
struct Arrived {
    count: u32,
}

fn run(command: &str) -> Result<String, String> {
    let (verb, rest) = command.split_once(' ').unwrap_or((command, ""));
    let (actor, rest) = rest.split_once(' ').unwrap_or((rest, ""));
    let actor = actor.to_string();
    match verb {
        "count" => Ok(Arrived::with(|s| s.count).to_string()),
        "flood" => times(rest, || send(actor.clone(), b"hello".to_vec())),
        "ask" => request(actor, rest.as_bytes().to_vec()).map(text),
        "call" => {
            let no_options = Value::Option {
                inner_type: ValueType::Bool,
                value: None,
            };
            let run = String::from("theater:simple/wait-test.run");
            unwrap(rpc_call(actor, run, Value::String(rest.to_string()), no_options))
        }
        "open" => open_channel(actor, rest.as_bytes().to_vec()),
        "stream" => {
            let channel = open_channel(actor, b"count".to_vec())?;
            times(rest, || send_on_channel(channel.clone(), b"hello".to_vec()))
        }
        _ => Err(format!("no such command: {command}")),
    }
}

/// Do it `n` times, or say how many went before the one that failed, and why.
fn times(n: &str, mut act: impl FnMut() -> Result<(), String>) -> Result<String, String> {
    let n: u32 = n.parse().map_err(|_| format!("not a number: {n}"))?;
    for sent in 0..n {
        act().map_err(|why| format!("after {sent}: {why}"))?;
    }
    Ok(format!("sent {n}"))
}

/// The text inside an rpc's results: the transport's, then the callee's own.
fn unwrap(value: Value) -> Result<String, String> {
    match value {
        Value::Result { value: Ok(v), .. } => unwrap(*v),
        Value::Result { value: Err(v), .. } => Err(match *v {
            Value::String(s) => s,
            other => format!("{other:?}"),
        }),
        Value::String(s) => Ok(s),
        other => Err(format!("not text: {other:?}")),
    }
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).into_owned()
}

fn result(ok_type: ValueType, value: Result<Value, String>) -> Value {
    Value::Result {
        ok_type,
        err_type: ValueType::String,
        value: value.map(Box::new).map_err(|e| Box::new(Value::String(e))),
    }
}

fn ok_unit() -> Value {
    result(ValueType::Tuple(vec![]), Ok(Value::Tuple(vec![])))
}

fn arrived() -> Value {
    Arrived::with_mut(|s| s.count += 1);
    ok_unit()
}

#[export(name = "theater:simple/actor.init")]
fn init(_config: Value) -> Value {
    Arrived::set(Arrived { count: 0 });
    result(
        ValueType::Tuple(vec![]),
        register().map(|_| Value::Tuple(vec![])),
    )
}

#[export(name = "theater:simple/wait-test.run")]
fn run_export(command: String) -> Value {
    result(ValueType::String, run(&command).map(Value::String))
}

#[export(name = "theater:simple/message-server-client.handle-send")]
fn handle_send(_message: Vec<u8>) -> Value {
    arrived()
}

#[export(name = "theater:simple/message-server-client.handle-request")]
fn handle_request(_request_id: String, message: Vec<u8>) -> Value {
    let bytes = ValueType::List(Box::new(ValueType::U8));
    result(
        ValueType::Option(Box::new(bytes.clone())),
        run(&text(message)).map(|answer| Value::Option {
            inner_type: bytes,
            value: Some(Box::new(Value::List {
                elem_type: ValueType::U8,
                items: answer.into_bytes().into_iter().map(Value::U8).collect(),
            })),
        }),
    )
}

#[export(name = "theater:simple/message-server-client.handle-channel-open")]
fn handle_channel_open(_channel_id: String, message: Vec<u8>) -> Value {
    let accept = Value::Tuple(vec![
        Value::Bool(run(&text(message)).is_ok()),
        Value::Option {
            inner_type: ValueType::List(Box::new(ValueType::U8)),
            value: None,
        },
    ]);
    result(accept.infer_type(), Ok(accept))
}

#[export(name = "theater:simple/message-server-client.handle-channel-message")]
fn handle_channel_message(_channel_id: String, _message: Vec<u8>) -> Value {
    arrived()
}

#[export(name = "theater:simple/message-server-client.handle-channel-close")]
fn handle_channel_close(_channel_id: String) -> Value {
    ok_unit()
}
