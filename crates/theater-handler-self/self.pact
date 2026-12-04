// Theater Runtime Interface
//
// Core runtime capabilities for actors: logging, shutdown, and failing.

interface self {
    @package: string = "theater:simple"

    exports {
        // Log a message to the actor's log stream
        log: func(msg: string)

        // Return this actor's own id as a string
        self: func() -> string

        // Shutdown the actor with optional final data
        shutdown: func(data: option<list<u8>>) -> result<_, string>

        // Stop the actor as failed, recording why (0279): what an export's err
        // doesn't do (an err is an answer to its caller), and what a trap does
        fail: func(reason: string) -> result<_, string>
    }
}
