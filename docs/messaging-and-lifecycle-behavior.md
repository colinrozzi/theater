# Messaging and lifecycle: what actually happens

A reference for how Theater **behaves today**, read from the source. Use it
before designing anything that depends on delivery, ordering, or death
notices, so the behavior doesn't have to be found again from the code.

- Every statement cites a file and line. All were checked at commit
  `99288971` (2026-10-24). If the code has moved since, re-check the
  statement before relying on it, and update this page.
- This page describes behavior, not intent. Where the code and another doc
  disagree, it says so ("Known gaps").
- Paths below are under `crates/`. "ms" means
  `theater-handler-message-server/src/lib.rs`, and "rt" means
  `theater/src/theater_runtime.rs`.

For the design and vocabulary of links and monitors, see
[actor-relationships-and-lifecycle.md](actor-relationships-and-lifecycle.md).

## 1. Message delivery

### 1.1 The router

All messages, channel opens, and channel messages go through **one router
task**, `MessageRouter::router_task`. Its command queue holds 10000 (ms:177).
It handles one command at a time.

Each actor gets a **mailbox of 100** messages when it calls `register()`
(ms:863). Before that, there is no mailbox, and sends to it fail (§1.2). A
per-actor task takes messages from the mailbox in order and calls the
actor's export. That call then goes through the actor's operation queue (also
100, rt:825), and the actor runs one operation at a time.

The router delivers with `mailbox.send(msg).await` (ms:281). So **when one
actor's mailbox is full, the router waits, and no other actor gets messages
until that mailbox has room.** This is backpressure, not loss. It is a known,
deliberately deferred issue.

### 1.2 `send` (one-way)

- The sender gets `Ok` once the message is **in the target's mailbox**
  (ms:277-282). It does not mean the handler ran or succeeded.
- The sender gets `Err("Actor not found")` only when the target has no
  mailbox: it never registered, or it stopped (ms:285).
- If the target's handler fails, the receiver logs it (ms:888). The sender is
  not told. A `handle-send` that returns err is recorded in the target's chain
  (a `WasmError` event) and the target keeps running (0279).
- Order: messages from one sender to one target arrive in order (the router is
  sequential and the mailbox is first-in, first-out). There is no ordering
  across different sender/target pairs.
- Nothing is persisted or retried. Messages in a mailbox when its actor stops
  are lost.

### 1.3 `request` (the caller waits for a reply)

- The caller gets the bytes that `handle-request` returned.
- **An err is an error answer.** If `handle-request` returns err, the caller
  gets `Err(<the guest's text>)` and the target keeps running (0279; test
  `an_exports_err_goes_to_its_caller_and_the_actor_keeps_running`, 2026-12-03).
  A target without `handle-request` answers `Err("Function not found: …")` and
  keeps running (0278). A trap answers with its error, and the target stops
  (§2.1).
- **Deferred replies don't work.** `respond-to-request` and `cancel-request`
  (ms:1016, ms:1044) look the id up in `outstanding_requests`, but nothing
  inserts into that map: `process_actor_message` takes it as
  `_outstanding_requests` and never uses it (ms:540).
- There is no timeout of its own. The only bound is the 3000 s operation
  timeout on the export call (`theater/src/actor/types.rs:16`).

### 1.4 Channels

- **Open:** the router sends the open to the target and then **waits for the
  target's `handle-channel-open` answer inside the router task** (ms:325). For
  that time, message delivery stops for everyone (§1.1).
- **Message:** `Ok` means "in the other side's mailbox" (ms:394), as for
  `send`. Order is first-in, first-out. A failed handler is logged only.
- **Close:** best effort; the notice to the other side ignores send errors
  (ms:416-443).
- Nothing is persisted or retried.

## 2. Death

### 2.1 How actors die

`initiate_teardown` in rt is the single stop decision. It records one
`Lifecycle(Terminated { cause })` event on the actor's chain. A second stop is
a no-op. The causes are `Completed { final_state }`, `Panicked { error }`,
`Stopped`, `Killed`, and `PeerKilled { peer }`.

An export call ends in one of three outcomes (0279, colin 2026-12-03):

- **ok:** an ordinary return.
- **err** (the export returned `result::err`): its answer, which goes to
  whoever called it, and the actor keeps running. The runtime tells it from a
  trap by `pack_bridge::GuestErr` and passes it on as `ActorError::Returned`
  (`theater/src/actor/runtime.rs`, the call's error arm). For a request the
  caller is the requesting actor (§1.3). For calls the runtime makes, the
  runtime decides: **init's err stops the actor** (spawn fails, as before);
  a tick's or a one-way message's err is recorded in the chain (`WasmError`)
  and the actor keeps running. Before 0279, every err stopped the actor. So an
  actor whose tick keeps answering err records one `WasmError` per tick, at
  the tick's rate, instead of stopping after the first: a watcher that took a
  stop as the failure sign should read `WasmError` events, and an actor that
  means to stop should call `panic`.
- **A panic kills the actor:** a trap, or `panic(reason)`. A trapped call sends
  `TheaterCommand::ActorError`; `theater:simple/self.panic(reason)` sends the
  same with `ActorError::Panicked(reason)`. `handle_actor_error` then
  force-stops the actor with `Panicked { <why> }`. Its graceful shutdown
  handlers do not run. The call that ran `panic` still returns its answer
  first (test `panic_stops_the_actor`).
- **A trapped actor never runs again** (t-16fae9b3fdd8, colin 2026-12-25). A trap
  can come halfway through a handler, with the actor's state half-written. So
  the instance refuses every call from then on (`PackInstance::trapped`), and
  the actor's phase is `Failed`, which only shutting down follows. Until it is
  gone, `Resume`, `get-state` and every call queued behind the trap answer
  `ActorError::Panicked(<why>)`. Init answering err ends in `Failed` too. A
  supervisor starts it again from init (§2.4). Running out of time is a trap:
  a call has 300 s, and init has 60 s. There is no fuel. A trap in `get-state`
  counts too. (Tests: `theater-tests/tests/trap_is_terminal_test.rs`.)
- A call to an export the actor doesn't have answers `FunctionNotFound` and
  leaves it running (0278).
- Arguments the export can't read (a wrong type, a contract not met) are
  answered as `ActorError::Returned`, and the actor keeps running. Before
  t-16fae9b3fdd8 they stopped it, so any caller could stop any actor.

### 2.2 Who hears about it

Nobody, unless they subscribed. The terminal event goes only to the chain's
subscribers (§3). There is no default notice to a parent or to the host.

### 2.3 Lineage

The runtime does not record who spawned whom. `GetActors` always reports the
parent as `None` (rt:521-528). `SubscribeToSpawns` (`theater/src/messages.rs:379`)
does carry the parent id, so a host that wants lineage can keep it from that
stream. **Stopping a parent does not stop its children.**

The runtime handler's `children` grant (0284) keeps its own lineage: the ids
that actor's handler spawned, in memory only. It lets the parent stop, kill and
inspect those children and no other actor. A parent that restarts starts with
an empty set, so children it started before are out of its reach (and still
running) until they end or the daemon restarts.

### 2.4 Restart

There is none in the runtime. The unused `RestartActor` command, which only
ever returned "Actor restart not implemented", was removed (ticket 0053 T5,
2026-11-03). Restarting is a supervisor spawning again: a new id, starting
from its original init value.

## 3. Watching other actors

### 3.1 The chain

Every actor has an event chain: export calls, host calls, lifecycle events.
**The runtime does not keep the events.** Each one is hashed, sent to
subscribers, and dropped; only the head hash is kept
(`theater/src/chain/mod.rs:6-10`). Anything that needs a record must
subscribe and store it.

**Host calls are recorded generically.** A handler doesn't record its own
events. After every host function returns, `RecordingInterceptor` adds an
event of type `<interface>/<function>` (for example
`theater:simple/filesystem/rename`) holding the input and output
(`theater/src/interceptor.rs:55-64`). On replay,
`ReplayRecordingInterceptor::before_import` returns the next recorded output
for that function, and the host function isn't run
(`theater/src/interceptor.rs:134-143`). So a replayed filesystem write does
not touch the disk. (Checked at `d6148f98`, 2026-10-25.)

**Delivery to subscribers is strict.** Each event is sent with
`.send().await` to each subscriber (`theater/src/chain/mod.rs:125`), so **a
slow subscriber slows the actor it watches**, and through it anything waiting
on that actor.

### 3.2 Host-side tools

| Tool | Gives | Notes |
|---|---|---|
| `TheaterRuntime::add_global_subscription(tx)` (rt:280) | Every chain event of **every actor spawned after the call** | Added as an ordinary chain subscriber (rt:851), so it is strict (§3.1): drain it quickly. theater-cli uses it (`theater-cli/src/commands/spawn.rs:179`). |
| `TheaterCommand::SubscribeToActor { actor_id, event_tx, response_tx }` (rt:569) | One actor's chain, from now on | Optional reply (`SubscribeReply`): `Subscribed`, `NoSuchActor`, or `AlreadyTerminated(cause)` if the actor is already `Stopping` (its terminal was emitted; the subscriber isn't added). Decided on the command loop, where the terminal is emitted and the chain removed, so a subscriber either sees the terminal or is told why not. (Ticket 0053 T1, 2026-11-03; tests in `theater-tests/tests/supervisor_actor_test.rs`.) |
| `TheaterCommand::SubscribeToSpawns` (`messages.rs:379`) | One row per spawn, with the parent id | |

To learn when any actor dies, a host subscribes globally and keeps only events
that match `theater::subscription::any_termination()`
(`theater/src/subscription.rs:40`).

### 3.3 Actor-side tools (the `lifecycle` handler)

All three subscribe the caller's handler to the subject's chain and match each
event **in the host** (`theater-handler-lifecycle/src/lib.rs`).

| Call | Pattern | On a match |
|---|---|---|
| `link(subject)` (l.306) | `abnormal_termination()` (l.317): every cause but `Completed` | The caller is stopped with `PeerKilled`. Directed: `A link B` stops A when B dies, not the reverse. A subject that completes normally doesn't stop A (ticket 0053 T4, 2026-11-03; tests `link_does_not_fire_on_completed`, `link_fires_on_panicked`) |
| `monitor(subject)` (l.328) | `any_termination()` (l.339): **terminal only** | `handle-actor-event(subject, event-type, data)` once, when the subject dies |
| `monitor-filtered(subject, pattern)` (l.350) | The caller's pattern | `handle-actor-event` for matching events only |

`link`, `monitor` and `monitor-filtered` return `err("no such actor")` or
`err("already terminated: <cause>")` when the runtime refuses the
subscription (above), and keep no local entry. When the subject's terminal
event arrives, the handler forgets that subject, so a later call on it asks
the runtime again. (Ticket 0053 T1, 2026-11-03.)

**To be told when an actor dies, use `monitor(subject)`.** Matching happens in
the host, so the watcher's wasm runs once, at the death. The cause is in
`data`, encoded as pack bytes. (Terminal-only since ticket 0053 T3,
2026-11-03; before that a bare `monitor` used `Pattern::any()`. Tests:
`plain_monitor_is_terminal_only`, `mutual_plain_monitors_stay_responsive` in
`theater-tests/tests/supervisor_actor_test.rs`.)

**To watch a child from its very first event, give `runtime.spawn` the option**
`monitor: some(pattern)`. A monitor gets no backfill, so a `monitor-filtered`
after the spawn may miss init. Given at the spawn, the watch is on the child's
chain before the child can run, and its first event is init's call. With
`wait: false`, `spawn` answers as soon as init is queued, so an init that waits
doesn't hold the spawner, and `kill-actor` ends it. A failed init is then on the
chain, its error and after it the terminal event. With `wait: true` it answers
once init is done, however long that takes; the answer of a failed init has no id,
though a watch given gets that child's events all the same. The watch is made by
the caller's own lifecycle handler, which the runtime handler reaches through
`HandlerContext::monitor`; an actor denied that handler is refused the watch.
(Tickets t-ffb054d601ce and t-dec8ec; tests in
`theater-tests/tests/spawn_test.rs`.)

**Init comes before any other call**, whoever makes it. `SpawnActor` is one turn
of the runtime's command loop (`TheaterRuntime::spawn_actor`): queue its init,
set the actor up, register it, tell spawn subscribers, answer. Init is on the
queue before the actor's task starts, so its own handlers, which have its handle
from setup on, come after init too. Everyone else gets a handle from the loop,
and only to a registered actor. `get-actor-state` runs the guest's `get-state`,
so it waits its turn in the same queue; the loop doesn't wait
for the answer. An actor whose manifest has a replay handler is given the recorded
init in the same place, whatever initial state the spawn has, and the handler
replays the calls after it; with a chain that doesn't begin with init there is
none. An actor that exports no init has nothing to do at its start, and is
started: its chain has init's call and result all the same.

**A child outlives its spawner.** Nothing ends the children of an actor that ends,
also if it's killed during the call of `spawn`: the runtime finishes that start,
and the child runs on with nobody watching. (Ending them is ticket t-5f18da.)

**The handler never waits on the watcher's wasm** (ticket 0053 T2,
2026-11-03). A drainer reads the handler's chain channel continuously,
matches, stops the caller for a link at once, and queues monitor deliveries;
a second loop makes the wasm calls. So a watcher can't hold up the actors it
watches. The queue holds 256 events (`DELIVERY_QUEUE_CAP`); past that,
non-terminal events are dropped and counted per subject, and the next
delivery for that subject is preceded by one with event-type
`monitor-dropped:<n>` and empty data. Terminal events are never dropped. Each
event is delivered once, however many of the caller's monitors on that
subject match it. `link` / `monitor` of the caller itself is
`err("cannot link/monitor self")`.

A broad `monitor-filtered` (e.g. `Pattern::any()`, the whole chain; the guest
preset is `theater_guest::filters::everything()`) still floods: every
matching event of the subject becomes a wasm call in the watcher. Two actors
that watch each other this way feed each other events without end (each
delivery adds events to the watcher's own chain). Before T2 they deadlocked on
the first call, once both channels were full (theater#235 §1.2); now they stay
responsive and drop the excess. Tests: `self_monitor_is_an_error`,
`mutual_whole_chain_monitors_stay_responsive_and_report_drops` in
`theater-tests/tests/supervisor_actor_test.rs`.

## 4. Known gaps

- `initiate_teardown` emits the terminal event on the runtime's command loop,
  and chain delivery is strict (§3.1), so one subscriber whose channel is full
  stalls every runtime command until it drains (rt:1094; checked at
  `c1941b60`, 2026-11-03). The lifecycle handler's channel no longer fills
  (its drainer, §3.3), so this is down to other subscribers: host-side ones
  such as a global subscription.
- A full mailbox or a slow channel accept stalls the router for everyone
  (§1.1, §1.4).
- Deferred request replies don't work (§1.3).

## 5. Keeping this page true

When you change any behavior above, update this page in the same PR. When you
learn something about delivery or lifecycle by reading the source, add it here
with a file and line, and the commit you checked.

## 6. Permissions at spawn

Checked on branch `permissions-narrow-on-spawn` (ticket 0069, 2026-11-06).
Paths are under `crates/`; "rt" is `theater/src/theater_runtime.rs`.

- **An actor's set comes from its spawner.** With `parent_id` set (as
  `runtime.spawn` sets it), the actor's effective `HandlerPermission` is its
  spawner's, narrowed by its own `permission_policy`, and its handlers are
  copies of the spawner's own, not the host's (rt:883-934, rt:1284). An actor
  the host started (`parent_id: None`) gets root narrowed by its policy and
  the host's handlers. If the spawner is no longer running the spawn is
  refused (rt:929).
- **A `[[handler]]` block can only narrow.** For a spawned actor it is checked
  twice before anything is instantiated: against the effective set
  (`validate_manifest_permissions`, `theater/src/config/enforcement.rs`,
  called at rt:1297), and against the spawner's own handler config by
  `Handler::check_child_config` (`theater/src/handler/mod.rs:203`). filesystem
  requires the path, with symlinks resolved and no `..`, to be inside the
  spawner's root, and store the same for `base_path` (both through
  `check_path_within` in `theater/src/config/enforcement.rs`); http-client
  requires `allowed_hosts` to be a subset (`theater-handler-http-client/src/lib.rs:130`);
  process requires `allowed_programs` and `max_processes` within the
  spawner's, and no `inherit_env` the spawner lacks
  (`theater-handler-process/src/lib.rs:134`). Since ticket 0075
  (2026-11-07): udp requires `allowed_bind_ports`, `allowed_peers` (each
  entry starting with one of the spawner's prefixes) and
  `allowed_multicast_groups` within the spawner's and `max_sockets` no
  higher (`theater-handler-udp/src/lib.rs:424`); tcp requires
  `allowed_listen` and `allowed_connect` within the spawner's,
  `max_connections` no higher, `listen` and `idle_timeout_secs` unset or the
  spawner's, TLS `cert`/`key`/`ca_cert` only the spawner's own files and
  `skip_verify` only if the spawner skips (`theater-handler-tcp/src/lib.rs:188`);
  keys requires each `keys` entry (a key name or `prefix*`) to be covered
  by the spawner's (`theater-handler-keys/src/lib.rs`, `block_grant`);
  podman refuses any setting (`theater-handler-podman/src/lib.rs:73`);
  terminal requires the spawner's `raw_mode`
  (`theater-handler-terminal/src/lib.rs:208`). A replay block's `chain`
  must be a file inside the spawner's filesystem root, checked by
  `HandlerRegistry::check_child_path` before the runtime reads it
  (rt:1301, `theater/src/handler/mod.rs:224`); a spawner with no
  filesystem handler, or only a temporary root, admits none. Other
  handlers (random, timer, and the config-less ones) accept any config
  (the default `check_child_config`). A block that is left out inherits
  the spawner's config.
- **A deny block takes a handler away** (ticket 0352, 2026-12-19). Any
  `[[handler]]` block may be `deny = true` and nothing else:
  `[[handler]] type = "podman"` / `deny = true`. That handler is left out
  of the actor's registry (`HandlerRegistry::clone_with_configs`,
  `theater/src/handler/mod.rs`), host-started or spawned, so the actor
  doesn't hold it and, since a child's handlers are copies of its
  spawner's, no descendant gets it back whatever its manifest says. It is
  the only way to keep podman, loop or terminal from a child (they have no
  `permission_policy` entry and nothing to narrow). An actor whose package
  imports a denied handler's interface is refused at spawn with
  `No handler provides interface '...'`; it never runs.
  `HandlerRegistry::check_deny_blocks` (same file, called on the host's
  registry at the start of `create_handler_registry_for_manifest`) refuses
  `deny = false`, a deny block with other settings, a deny block beside
  another block of its type, and a type the host has no handler for
  (`no handler type 'podmen'`), so a misspelt deny can't fail open.
  Denying a type the host has but the spawner doesn't is accepted.
  Which to use: a `permission_policy` disallow keeps the handler and
  refuses each call (`capability not granted`; for every policy once
  ticket 0353 lands); a deny block removes the handler. For podman, loop and
  terminal, which have no policy, a deny block is the only way. Tests: `a_deny_block_leaves_the_handler_out_*`
  and `a_denied_handler_is_gone_*` in
  `theater-tests/tests/spawn_permissions_test.rs`.
- **tcp address allowlists** (ticket 0075 follow-up, 2026-11-07).
  `allowed_listen` and `allowed_connect` (`theater-handler-tcp/src/lib.rs:85`)
  are checked by `listen()`, `connect()` and `connect-async()` before any socket is made
  (lib.rs:1382, lib.rs:1296, `check_address` at lib.rs:145). An entry is
  `"host:port"` or `"host"` (any port); hosts compare as written, ignoring
  case, and nothing is resolved: `"127.0.0.1:7800"` refuses
  `localhost:7800`, and `"localhost:7800"` admits only `localhost:7800`
  (checked on the name the actor passed, not on what it resolves to).
  `None` admits any address, which is the default. `TcpHandlerConfig::listen` is still never read.
  `idle_timeout_secs` and `max_connections` live on state shared by every
  tcp actor in the runtime: `max_connections` limits nothing. The shared state
  is made with none (`TcpHandler::new`, lib.rs:858), a manifest's value only
  narrows its children's (lib.rs:227), and the one check
  (`check_connection_limit`, lib.rs:794) runs in `connect()` and `connect-async()`,
  never on an accepted connection, so a listener's connections are uncapped
  whatever a manifest says (checked at 82a4106, 2026-12-09, fern, experiment
  0342: an actor that needs a cap counts in its own code, as field-node's
  gate does); the last manifest to set
  `idle_timeout_secs` sets it for all. `connect_timeout_secs` and
  `client_handshake_timeout_secs` (ticket 0303, 2026-12-06) are each actor's
  own: `connect()` gives up on the TCP connect after the first, and the
  client TLS handshake (`connect()`'s, and `upgrade-to-tls-client`, which
  holds the connection's lock while it runs) after the second, closing the
  connection. Unset is 10 s for both (the server handshake's
  `TLS_HANDSHAKE_TIMEOUT`); `0` is no deadline. A child may set either to
  anything: they bound only how long that actor waits. Before them a peer
  that never answered held the calling actor until the kernel gave up on the
  connect (minutes), or forever in the handshake.
  udp's peer check is a string prefix,
  so `"10.0.0.1"` also admits `10.0.0.10` (`theater-handler-udp/src/lib.rs:505`).
- **keys: no block, no keys** (2026-12-06). Unlike the handlers above, a
  left-out `keys` block is not inherited: an actor with none, host-started
  or spawned, may use no key. An instance keeps what it may use apart from
  what it may grant a child: the host's template may grant every key but use
  none, and so may every copy of it, so the grant fails closed. A block sets
  both to its entries. `create_instance(None)` can't tell a spawned actor
  with no block from the copies the registry makes to run an actor
  (`get_handlers`, `actor/runtime.rs:273`) and to give its children theirs
  (`theater_runtime.rs:1346`), so such an instance clears both in
  `set_permissions`, which only `clone_with_configs` calls (once per actor,
  `handler/mod.rs:205`); a path that skipped it would leave a child its
  spawner's keys, never more. The key directory is the host's
  (`StandardHandlers::key_dir`); keep it outside every actor's filesystem
  root, by path text too, since the handler can't see other grants. What
  the chain holds: every call's input and output, so key names, signed
  data, signatures, public keys, sealed boxes and what `open` returns. A
  sealed event's plaintext is therefore readable by anyone who can read the
  opening actor's chain. Never a key or an ephemeral secret
  (`no_key_or_ephemeral_secret_is_ever_recorded`).
- **A transfer needs the capability on the receiving side** (ticket 0076,
  2026-11-07). Each actor's process and tcp handler records what that actor
  may hold in the state the handler shares across actors when its host
  functions are registered, and drops it at shutdown
  (`theater-handler-process/src/lib.rs:1268`,
  `theater-handler-tcp/src/lib.rs:1258`). `process.transfer` refuses a
  target with no entry, or whose config or grant does not admit the
  process's program or is at its process limit
  (`theater-handler-process/src/lib.rs:924`, checked at :1801). tcp
  `transfer` and `transfer-async` refuse a target with no entry, or whose
  `allowed_connect` (for a `connect()`ed connection) or `allowed_listen`
  (for one accepted on `listen()`) does not admit the address the
  connection was made against, as the actor wrote it
  (`ConnOrigin`, `theater-handler-tcp/src/lib.rs:419`; check at :508,
  called at :986 and :1792). The error is returned to the sender as
  `transfer refused: target <id>: ...`, and the resource stays with it.
  Every actor in a runtime gets every handler, so a target almost always
  has an entry: what refuses it is its grant (a policy that disallows
  process leaves it with none) or its config. "No entry" means a target
  that has stopped, is replaying (process skips registration when replay
  already provides the interface), or belongs to another runtime.
- **Who may call an actor over rpc** (ticket 0078, 2026-11-07). An actor's
  rpc config `callers` (`theater-handler-rpc/src/lib.rs:41`) says which actors
  may `rpc.call` it: `"any"`, `"spawner"`, `"children"` (actors it spawned
  directly) or an actor id; `[]` means no actor, only the host. A manifest
  block without `callers` (a bare `[[handler]] type = "rpc"`) keeps the rule
  the actor would have without it, the host's or its spawner's; with no rule
  anywhere, any actor may call (the default). Its spawner may always call it. The caller's rpc
  handler checks the target's rule before calling (lib.rs:86, called at
  lib.rs:353) and returns `rpc refused: <target> accepts calls from: <rule>
  (not <caller>)`. Each actor's rule and parent are recorded in state shared
  by every rpc instance when its host functions are registered (lib.rs:297)
  and dropped at shutdown; a target with no record takes any caller. The
  parent reaches handlers as `HandlerContext::parent_id`, set from the spawn's
  `parent_id` (rt:947, `theater/src/actor/runtime.rs:309`). A child's
  `callers` may only name its spawner or what its spawner's list names
  (compared as written; lib.rs:48), and a child with no rpc block inherits its
  spawner's rule. Calls from the host through an `ActorHandle` (the
  theater-repl daemon's evaluate) are not rpc and are not checked.
- **Who may message an actor** (ticket 0085, 2026-11-08). The same rule for
  message-server: its config `senders`
  (`theater-handler-message-server/src/lib.rs:58`) takes the same values as
  rpc `callers`, with the same defaults, inheritance and narrowing
  (lib.rs:65). The sender's handler checks the target's rule (lib.rs:102) on
  `send`, `request` and `open-channel` (lib.rs:1076, 1115, 1232) and returns
  `message refused: <target> accepts messages from: <rule> (not <sender>)`.
  Rules are recorded when host functions are registered (lib.rs:895) in state
  shared by every message-server instance, and dropped when the actor stops
  (lib.rs:865, 1050). Messages on a channel that is already open are not
  checked (the target accepted the channel), and neither are messages the
  host puts on the router directly (`MessageRouter::route_message`).
- **The set is fixed at spawn.** `set_permissions` is called once, when the
  actor's handlers are made (`theater/src/handler/mod.rs:188`). Nothing
  changes a running actor's set.
- **What is checked at call time:** filesystem, http-client (the grant's
  `allowed_hosts`/`allowed_methods` on top of the config's allowlist,
  `theater-handler-http-client/src/lib.rs:181`; every redirect hop's host
  against both lists too, no https-to-http hop, at most the grant's
  `max_redirects` or 10, `build_client` at lib.rs:129; before 0355 redirects
  were followed to any host, 2026-12-13; a response body read only up to the
  grant's `max_response_bytes` or 10 MiB, streamed so a longer one fails
  before it is all buffered, `response_cap` and `do_request`; the whole request ended at the grant's `timeout` or 60 s, `request_timeout`), process (grant's
  `allowed_programs`/`max_processes`, `theater-handler-process/src/lib.rs:180`)
  and runtime; udp and tcp check their config's lists, and rpc and
  message-server their `callers`/`senders` rule. tcp and rpc check no grant
  (they have no policy).
- **Every policy with a handler is enforced** (ticket 0353, 2026-12-19,
  test `a_disallowed_policy_refuses_its_handler` in `theater-stage/src/lib.rs`).
  Before 0353 only file_system, http_client, process and runtime were: a
  disallow on store, random, timing or message_server was accepted and did
  nothing. Now those four handlers take their slice in `set_permissions`, and
  with none every function of their interface is defined to refuse
  (`define_refused`, `theater/src/pack_bridge.rs`): a function returning
  `result<_, string>` answers `err("permission denied: <type> capability not
  granted (permission_policy.<policy>)")`, any other (random's `random-u64`
  and `uuid`, timer's `now`, message-server's `list-outstanding-requests`)
  fails at the host with that text, which the guest sees as a failed call.
  The handler stays in the actor's set (0352's `deny = true` removes one).
  A message-server without the grant can't `register`, so it never joins the
  router and can neither send nor receive. Restricts: random holds
  `random-bytes` to `max_bytes`, `random-range`'s largest value (max - 1) to
  `max_int`, refuses `random-u64` unless `max_int` is `u64::MAX`, and refuses
  everything when `allow_crypto_secure` is false (every source it has is
  cryptographically secure); timer holds `set-interval`'s interval to
  `min_sleep_duration..=max_sleep_duration`. store and message_server grants
  have no fields. A refused http-client request now says "capability not
  granted" too, before the config's host list is checked.
- **environment and http_framework have no handler** (0353). Nothing they
  grant is reachable, so `inherit` and `disallow` are the same, and a
  `restrict` (which would limit nothing) is refused at spawn, for a
  host-started actor too (`HandlerPermissionPolicy::check_enforced`,
  `theater/src/config/inheritance.rs`, called first in
  `create_handler_registry_for_manifest`). Test
  `a_restrict_no_handler_enforces_is_refused` (`theater-tests/tests/actor_grants_test.rs`).
- **Reading an actor's grants** (0353). `TheaterCommand::GetActorGrants`
  answers `ActorGrants { handlers, permissions }` from the runtime's record:
  the types of the handlers the actor runs with, in registry order (a replay
  handler first when it replays), and its effective `HandlerPermission`, the
  set its handlers were given. `None` for an actor that isn't running. Actors
  read it through the runtime interface's `get-actor-grants(id)` (inspect, or
  `children` for its own), as JSON: `{"handlers": [...], "permissions":
  {"store": null, "random": {"max_bytes": 8, ...}, ...}}`, every one of the
  ten policies named, `null` where not granted. Adding the function doesn't
  change what an actor built against the older interface verifies: imports
  are checked by the subset hash of the functions it imports
  (`actor/runtime.rs:432`). Test `grants_are_the_running_handlers_and_the_narrowed_permissions`.
- **An actor started with no manifest and no spawner** now gets its handlers
  through `clone_with_configs` with the set it is recorded with (root under
  the default policy), as every other actor does; before 0353 its handlers
  were the host's templates as registered, whatever grant those carried.
- **Restricting a list that is unrestricted** (`None`) gives the restriction
  (`intersect_options` in `theater/src/config/permissions.rs`). Before
  0069 it gave `None` (unrestricted), so a policy that limited hosts did nothing.

## 7. A tcp send's bound (0322)

Checked on branch `tcp-timeout-closes` (ticket 0322, 2026-12-07),
`theater-handler-tcp/src/lib.rs` (`send_bounded`, `tcp_read_loop`), test
`a_timed_out_send_on_an_active_connection_closes_the_socket`.

- A send with a write bound that runs out drops the stream at once, with no
  graceful TLS shutdown (that would wait to flush the very records the peer
  isn't reading, #264), and forgets the connection.
- **For an active (`active`/`active-tls`) connection that drop also ends its
  read loop**, through the connection's own cancellation token (a child of the
  actor's). Before 0322 it didn't: the read loop held the read half, and a TLS
  stream's halves share one socket, so the socket stayed open, the peer never
  saw a close, and the server kept a read task and an fd for every cut
  (server2's peer, behind server3's gate with its 5 s bound, waited out its
  silence check every 3 minutes). Now the socket closes when the read half is
  dropped and the peer reads to the end of the stream.
- `close` is unchanged: it shuts the write side gracefully (close_notify, then
  FIN) and the read loop ends when the peer closes too.

## 8. The peer certificate's hash (0325)

Checked on branch `tcp-peer-cert-sha256` (ticket 0325, 2026-12-07), test
`peer_cert_sha256_is_the_servers_certificate`.

- `peer-cert-sha256(connection-id)` gives the sha256 (lowercase hex) of the
  leaf certificate the server presented, on a connection the actor made with a
  client TLS handshake: `connect` with `client_tls`, or a plain `connect`
  upgraded with `upgrade-to-tls-client`. The hash is taken when the handshake
  completes and kept with the connection, so it is there in active mode too
  (the split stream no longer exposes the TLS session).
- A plain connection answers an error; another actor's connection answers "not
  owned by this actor".
- This is what a client signs over when it verifies the server by CA rather
  than by `pin_sha256`, which already names the hash (root's way in, hosts).

## 9. What an actor's stop gives back to the process (06b8bc6502ea)

Measured 2026-12-12 on theater-repl v0.1.87 (a private daemon) and on branch
`ticket-06b8bc6502ea`, `theater/src/pack_bridge.rs` (`CachingPackRuntime`),
tests `module_cache_drops_unheld_modules_on_a_miss` and
`module_cache_hits_on_identical_bytes`.

- **The instance's linear memory is returned at stop.** A Wisp session grown
  to a 32 MB heap put VmRSS at 130 MB; `stop` brought it back to 72 MB, and
  six stop/start/grow cycles on the same package stayed flat (72.0 MB after
  each stop). wasmtime's default on-demand allocator unmaps a memory when its
  store drops.
- **Compiled code was not.** `CachingPackRuntime` keeps one compiled module per
  distinct wasm (sha256 of the bytes). Before this branch, entries lived as
  long as the runtime, so every package a process had ever run stayed
  resident: five upgrades to new Wisp packages (1.6 MB wasm each) grew the
  daemon 81 → 120 MB with nothing running, and its anonymous executable and
  read-only mappings (compiled code and its metadata) held 44 MB for 7
  modules. That is the step server2's field-node upgrade left behind
  (201 → 248 MB, 2026-12-11).
- **Now** each `PackInstance` holds its module's `Arc` (`module`), and a cache
  miss first drops every entry only the cache holds. So an upgrade (stop the
  old bytes, then load new ones) frees the old version's code, and the cache
  stays the size of what is running. A hit never evicts: actors spawned again
  and again from the same bytes compile once.
- **What still stays:** cranelift's compile scratch, freed to glibc malloc but
  not to the OS. Compiling 18 distinct packages in a row in one process (debug
  build, cache bounded at one module) rose to ~240 MB and then held there;
  calling `malloc_trim(0)` after each compile held it at ~160 MB. It is
  bounded, not a leak.

## 10. Handler setup before init, and lifecycle draining (edb7ad4d)

Found 2026-12-11 on server2's one-CPU boot (two child inits hung forever) and
reproduced on a one-core daemon (`taskset`), theater 82a4106.

- **A handler's `init` runs before its actor's init.** The runtime calls each
  handler's `setup()` while starting the actor (`ActorRuntime::start_handlers`,
  `crates/theater/src/actor/runtime.rs`), so `Handler::init`, the synchronous
  part, has run before the actor is Running. Only the future `setup()` returns
  (`run()`) is spawned. Before, the whole `setup()` was spawned, and on a single
  worker its first poll could come after the actor's init had already called
  the handler. The timer's `set-interval` then found no actor handle, and a Wisp
  package's start reported "no timer". Test:
  `actor::runtime::tests::handler_init_runs_before_start_handlers_returns`.
- **An actor holds its instance's write lock for a whole call**, init included
  (the operation loop's `CallFunctionPack`). So a handler's task must never
  wait on the instance before doing work that someone else waits on.
- **The lifecycle handler drains at once.** Its drainer reads its chain-event
  channel (1024 slots), which carries its own actor's events and, through
  `SubscribeToActor`, those of every actor it links or monitors. Chains send
  to subscribers with `send().await` (back-pressure), so a drainer that stops
  freezes every actor feeding it once the channel is full. It used to look up
  the `handle-actor-event` export, under the instance lock, before draining. An
  actor's init (root's autostart, say) held that lock, and after 1024 events
  the subjects, and the init through them, blocked for good. Now the deliverer,
  the half that calls into wasm, looks it up at its first delivery. Its queue
  is bounded (`DELIVERY_QUEUE_CAP`, 256, then counted drops reported as
  `monitor-dropped:N`). Test: `tests::drains_subjects_while_its_actor_instance_is_held`
  (theater-handler-lifecycle).
- **Back-pressure stays, by decision.** A subscriber that stops reading still
  stalls the actor it subscribes to: the chain sends with `send().await`. A
  non-blocking delivery with gap signals (theater #289) was closed by colin on
  2026-12-12: an actor is tightly coupled to its subscriptions, which must
  accept and receive its events, so be careful what subscribes to what. It may
  be revisited later (ticket 7b82e9a7, branch `chain-never-blocks`).

## 11. `theater spawn`'s own subscription, and a root that spawns in its init (0350)

`theater spawn` subscribes to every actor's chain (`add_global_subscription`,
a channel of 256) to print and save events. Before theater #292 it read that
channel only in its main loop, after the root actor's spawn returned, and the
spawn returns after the root's `actor.init`
(crates/theater-cli/src/commands/spawn.rs, `response_rx.await`). Chains send
to subscribers with back-pressure (§10), so a root that spawns its children in
its init (host's root autostart) froze the whole process once 256 events from
those children were waiting unread. Each child blocked recording its next
event, its init couldn't return, so the root's couldn't, and the CLI never
reached its loop.

Seen on server2's boot with a seventh child (host #37, run 49056305216,
2026-12-13). gdb showed every thread parked (an async deadlock, not a spin),
and every actor's 1 s timer ticks stopped when field-node's init began. More
memory, a second core and either start order stalled the same way. Six
children stayed under 256.

Since #292 a task drains the subscription from the start into a queue of
65536 (`FORWARD_CAP`) that the loop reads. Past that, events are dropped and
counted ("N chain events not printed or saved"); terminations go on their own
queue and are never dropped, because the CLI exits on the root's. Verified on
host #38 (theater 94f1b6b): root listening in 9 s. The general rule: anything
that holds a subscription must read it while the actors it watches run,
including while it waits on one of them.

## 12. A guest call blocks its thread, and tokio is told (wisp t-a6ed73a96317)

An actor's guest code runs on a tokio worker and doesn't yield until it
returns. A task that the actor's loop had just woken sat in that worker's LIFO
slot, which other workers don't steal from. So when two calls were queued on an
actor, the first call's caller could get its answer only once the second had
ended, and a timeout around its wait couldn't fire either. In wisp, `theater-repl
inspect` hung through a long evaluation this way and then said the session wasn't
busy.

`PackInstance::call_guest` (`crates/theater/src/pack_bridge.rs`) now runs the
guest under `tokio::task::block_in_place`, which hands the worker's other tasks
to another thread first. A current-thread runtime has no other thread: there a
guest call still holds up everything else. Test:
`pack_bridge::tests::a_task_woken_before_a_guest_call_does_not_wait_for_it`.

## 13. Connecting without holding up the actor (t-6bf7cecab0bd)

Checked on branch `agent/connect-async-d7f3f5` (2026-12-30), tests in
`theater-tests/tests/connect_async_test.rs`.

- `tcp.connect` holds the calling actor until the address answers or
  `connect_timeout_secs` passes, and then for the TLS handshake if there is one.
  Calls to the actor queue meanwhile.
- `tcp.connect-async(address)` returns an id at once. The connect runs in a
  task of its own (`run_connect_async`, `theater-handler-tcp/src/lib.rs`), with
  the same deadlines and TLS, and its outcome arrives as a call to the actor's
  `theater:simple/tcp-client.on-connect(connection-id, outcome)`. On ok the id is
  the connection's, active and passive as after `connect`. Before that, and
  after an error, the id names no connection.
- What `connect` refuses before making a socket (`allowed_connect`, TLS that
  can't be built, the connection limit) `connect-async` refuses in its answer,
  and there is no event. Everything else, a name that doesn't resolve included,
  is told to `on-connect`.
- An `on-connect` that errors, or isn't exported, closes the connection, as a
  failed `handle-connection-transfer` does after `transfer-async`.
- **If the actor stops first**, the connect is dropped, its socket is closed
  and nobody is told. A peer that had already accepted sees the connection
  close (mid-handshake: with no close_notify). One that never answered sees no
  more SYNs. The actor's shutdown doesn't wait for this. A connect that
  completes just as the actor stops is closed too: it is added under the
  connection map's lock only if the actor isn't stopping, and the actor's cleanup
  takes that lock after saying it is.
- A connect under way can't be cancelled, except by stopping the actor: `close`
  on its id answers "Connection not found".
