// Theater Runtime Interface
//
// Core runtime capabilities for actors: logging, shutdown, and panicking.

interface self {
    @package: string = "theater:simple"

    exports {
        // Log a message to the actor's log stream
        log: func(msg: string)

        // Return this actor's own id as a string
        self: func() -> string

        // Shutdown the actor with optional final data
        shutdown: func(data: option<list<u8>>) -> result<_, string>

        // Panic: stop the actor, recording why (0279), as a trap does. An
        // export's err doesn't stop it (an err is an answer to its caller)
        panic: func(reason: string) -> result<_, string>
    }
}
