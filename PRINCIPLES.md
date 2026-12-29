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
with the instance, answer it as an error. That includes a call that can never complete: a
send or a request to an actor that is itself waiting on the sender is an error, not a hang.

*Decided 2026-12-25, with the one above; #300 stopped arguments of the wrong type ending an
actor. Calls that can never complete: 2026-12-27 (ticket t-0bc629).*

## Where it's going: a whole Theater node in the browser

The long-term goal is to run a full Theater node in a browser tab, so front ends can be
actors, the same as everything else. Until then, front ends start as pages served by
actors.

**So:** when a design would make a browser host harder, say so in its PR.

*Decided 2026-12-25 (ticket t-00d276).*
