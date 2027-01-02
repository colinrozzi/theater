# Principles

The decisions that shape Theater, with the reason for each, so they don't have to be
found again. Judge a change by these. When a change makes a new decision of this kind,
add it here in the same PR.

Each one says what was decided, why, what it means in practice, and where it was decided.

## The runtime facilitates, and keeps nothing it produces

Theater runs actors and carries their calls. It doesn't take ownership of storing their
results: not chains, not state, not what a dead actor left.

**Why:** anything the runtime keeps piles up, and has to be garbage collected. Doing that
well needs knowledge only the application has: what matters, and for how long.

**So:** the runtime hands things out, as events to subscribers or a reason to a
supervisor, and an application (keeper, a subscriber, a store actor) decides what to keep
and when to delete it. A feature that would have the runtime hold data for later belongs
in an application instead.

*Decided 2026-12-25, closing #301 (post-mortems kept by the runtime).*

## An actor owns its state

An actor's state lives inside its wasm module. Only arguments and results cross the
boundary, and the chain of inputs and outputs is the record. The runtime doesn't hold or
serialize state.

**Why:** it's the same rule as above, applied to state, and it makes state something that
can be rebuilt from the chain, not something the runtime must keep safe.

**So:** don't add a runtime feature that reads, stores or threads an actor's state. An
actor that wants its state seen exports `get-state`.

*Decided 2026-09: [docs/in-module-state.md](docs/in-module-state.md).*

## A trapped actor never runs again

When a call traps, that instance is finished. The caller gets an error, the actor ends with
the reason, and its supervisor decides what happens next: usually a new actor, started
from `init`. Nothing resumes it, and nothing restarts it from its last state.

**Why:** this is Erlang's "let it crash". A trap can leave memory half-written, so any state
after a trap is unknown, and it may be what caused the trap. The start is the only state
anyone has reasoned about. What must survive a restart is data held outside the
instance, such as an ntwk state machine's event log, which is checked again as it is read
back.

**So:** the instance refuses every call after a trap, and `Resume` refuses a trapped actor.
Recovery is the supervisor's job: keeper starts a dead app again from `init`.

*Decided 2026-12-25 (ticket t-16fae9); made so in #300.*

## Errors are values; only a trap ends an actor

A handler that returns an error, such as a `result` `err` or a Wisp error, has answered,
and the actor carries on. A caller that sends a bad request gets an error back. Only a
trap, which means the instance itself is broken, ends the actor.

**Why:** if bad input could end an actor, any caller could stop any actor. "Let it crash"
is about broken instances, not about refusing requests.

**So:** keep a sharp line between the two. When something is wrong with a call rather than
with the instance, answer it as an error.

*Decided 2026-12-25, with the one above; #300 stopped arguments of the wrong type ending an
actor.*

## An actor that waits holds up itself, never the runtime

An actor handles one call at a time, so a host function that waits holds up that actor and
whoever calls it. That's fine. What must never happen is that the whole runtime waits with
it: every other actor goes on, and the waiting one can still be killed.

**Why:** an actor that simply waits is often the simplest one to write and to read. In
Colin's words: "the goal is that the entire runtime does not lock up, not that any specific
actor doesn't wait. I think having actors that wait on things like that actually makes a lot
of sense and simplifies implementations a lot of the time".

**So:** nothing in the runtime's command loop, or in the delivery of events, waits for an
actor's code or for the network; where something still can
([docs](docs/messaging-and-lifecycle-behavior.md), "Known gaps"), that's a bug to fix. An
actor that must go on answering gives the waiting to another actor: `runtime.spawn`,
without `wait`, starts one whose init does the waiting, and hands over its chain from the
first event. Keeper's fetcher of packages is to be one. Where one actor has many waits at
once, a host function may also have a form that returns at once and tells the outcome later,
as an event: `tcp.connect-async` answers an id, and `on-connect` gets the connection or the
error under it. That's there for an actor that wants it, not something every host function
needs. What the actor started ends with the actor: a connect still under way is dropped and
its socket closed.

*The goal, and that an actor may wait: Colin, 2027-01-01, in the words above (ticket
t-ffb054d601ce). That changes what stood here before, that nothing an actor waits for on the
network should hold up its other callers. The rules under "So" were decided in building, same
ticket. The async connector: Colin, 2026-12-30: "I'm happy with an async connector" (tickets
t-a5909d and t-6bf7ce); its shape was decided in building, ticket t-6bf7ce.*

## There is one way to start an actor, and its init comes first

`runtime.spawn` is the only function that starts an actor, and `SpawnActor` the only command
behind it. The runtime puts init on the new actor's queue before it starts the actor's
task, and so before it registers or announces the actor: no call comes before init, whoever
makes it, the actor's own handlers too.

**Why:** how an actor starts is what everything else relies on. With several functions and two
commands, each order of steps had its own gaps: an actor could be found and called before its
init, or be left without one. In Colin's words: "I think the rebuilds are worth it, they are
within our control and simplicity and clarity in things like the spawn path are of the utmost
importance".

**So:** something new about starting is an option of `spawn`, not a function beside it. That
changes its signature, so an actor built on the old one is refused at setup, and is rebuilt.
Nobody can ask for an actor without init. Where a manifest has a replay handler, the recorded
init is the one the runtime queues, in the same place. What runs an actor's code goes through
its queue, `get-state` too. `spawn` doesn't wait for a child's end: whoever wants to know of it
monitors the child.

*One function, and the rebuilds: Colin, 2027-01-01, in the words above. Not waiting for the
end: Colin, same day: "yes, lets drop the wait fo rthe end!" The order of the steps comes
from the plan and its review, which Colin approved (ticket t-dec8ec). The plan left a replayed
init to its handler; that the runtime queues it too was decided in building, same ticket, as
a call could come before it.*

## A file in the store is whole or not there

The content store never writes a file in place. It writes to the store's own `tmp/`, then
renames the file to where it belongs.

**Why:** content already there is not written again, so a file cut short would be kept for
good, under a hash that isn't its own. A reader could also see a file half-written, or
empty.

**So:** every write in `theater-store` (content, labels, the `hash` file) goes through
`write_whole`, and returns only once the file is in place. This is about
readers and killed processes: nothing is fsynced, so a power cut can still lose or shorten
a recent write. Storing the same content again repairs a file of the wrong length.

*Decided in building, ticket t-3c173d.*

## A filesystem handler has one root, and its lists narrow within it

An actor's filesystem is one root. Several places in it, each read-only or writable, are
given by `allowed_paths` and `write_paths`, not by more roots. The lists hold for the
actor's children: a child with its own root has them in terms of that root.

**Why:** an actor's paths are relative to its root. With several roots, each would need a
name or an order, and a mode that says again what `write_paths` says. And a child gets at
most what its spawner has, which only holds if a path means the same place for both.

**So:** grant an actor the nearest directory that holds all it needs, and list the paths. A
permission that means something only beside a handler's config must be put in the child's
terms at spawn (`Handler::permissions_for_child`). A child root with nothing allowed in
it is refused.

*Decided in the plan and plan review on ticket t-9fe8f0 (2027-01-01).*

## Where it's going: a whole Theater node in the browser

The long-term goal is to run a full Theater node in a browser tab, so front ends can be
actors, the same as everything else. Until then, front ends start as pages served by
actors.

**So:** when a design would make a browser host harder, say so in its PR.

*Decided 2026-12-25 (ticket t-00d276).*
