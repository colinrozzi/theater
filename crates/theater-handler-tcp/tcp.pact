// Theater TCP Interface
//
// Raw TCP networking for actors.
// Provides connect, connect-async, listen, accept, send, receive, and close operations.
//
// Connection lifecycle:
// 1. accept() returns a connection in PENDING state (no data flows yet)
// 2. Call activate() to start using the connection, OR
// 3. Call transfer() to hand the connection to another actor
//
// Data modes (Erlang-style):
// - "passive": Data only received via explicit receive() calls (default after activate)
// - "active": Data pushed to on-data callback continuously
// - "once": Receive one chunk via on-data, then switch to passive
//
// Use set-active() to change the data mode after activation.

interface tcp {
    @package: string = "theater:simple"

    exports {
        // Connect to a remote TCP address, returns connection ID
        // Connection is immediately active in passive data mode
        connect: func(address: string) -> result<string, string>

        // Non-blocking connect: returns at once with an id, and the outcome
        // arrives later as a call to this actor's tcp-client.on-connect with
        // that id. On ok the id is the connection's, active in passive data
        // mode as connect's is; until then (and after an error) it names no
        // connection. on-connect is called once for each id returned, never
        // before the handler that called connect-async has returned. The
        // deadlines are connect's (connect_timeout_secs, then the TLS
        // handshake's). What connect refuses without connecting, such as an
        // address not in allowed_connect, is an Err here, with no on-connect.
        // If on-connect errors or isn't exported, the connection is closed.
        // If the actor stops first, the connect is dropped: its socket is
        // closed and on-connect isn't called.
        connect-async: func(address: string) -> result<string, string>

        // Start listening on address, returns listener ID
        listen: func(address: string) -> result<string, string>

        // Accept connection from listener, blocks until connection arrives
        // Returns connection in PENDING state - must call activate() or transfer()
        accept: func(listener-id: string) -> result<string, string>

        // Activate a pending connection so this actor can send/receive on it
        // Connection starts in passive data mode (use set-active to change)
        activate: func(connection-id: string) -> result<_, string>

        // Set data mode for a connection: "active", "once", or "passive"
        // - "passive": use receive() to get data (default)
        // - "active": data pushed to on-data callback continuously
        // - "once": one on-data callback, then switches to passive
        set-active: func(connection-id: string, mode: string) -> result<_, string>

        // Transfer a connection to another actor
        // Connection is activated in passive data mode for the target actor
        transfer: func(connection-id: string, target-actor: string) -> result<_, string>

        // Non-blocking transfer: flips ownership to the target and activates the
        // connection, then dispatches the target's handle-connection-transfer in
        // a detached task and returns immediately (without awaiting the target's
        // handler lifecycle). Use when one acceptor hands off many connections and
        // must not serialize on each target completing. If the target's handler
        // errors or traps, the connection is closed and dropped.
        transfer-async: func(connection-id: string, target-actor: string) -> result<_, string>

        // Get the peer address of a connection (works in pending or active state)
        peer-address: func(connection-id: string) -> result<string, string>

        // Positively report whether a connection is encrypted (TLS), client-
        // or server-side. Reads the live stream state (ground truth), so a
        // security-sensitive actor can HARD-require encryption before sending
        // sensitive bytes instead of inferring it from an upgrade-to-tls-server
        // result. Works in pending or active state; Err if the connection is
        // unknown, not owned, or already closed.
        is-tls: func(connection-id: string) -> result<bool, string>

        // Send data on connection, returns bytes written
        // Fails if connection is pending or not owned by this actor
        send: func(connection-id: string, data: list<u8>) -> result<u64, string>

        // Receive up to max-bytes, empty list means EOF
        // Fails if connection is pending, not owned, or in active/once mode
        receive: func(connection-id: string, max-bytes: u32) -> result<list<u8>, string>

        // Bound how long a passive receive() may block waiting for bytes.
        // timeout-ms = 0 disables (the default: receive blocks indefinitely,
        // the historic behavior). With a non-zero bound, a receive() that gets
        // no data within timeout-ms returns Err("timeout: ...") instead of
        // blocking forever — so a sequential actor cannot be permanently wedged
        // by a stalled peer; it errors that one read and stays alive. Actor-wide
        // (applies to all of this actor's passive reads, and no other actor's).
        // Additive: actors that never call it are unchanged.
        set-read-timeout: func(timeout-ms: u64) -> result<_, string>

        // Bound how long one send() may take. timeout-ms = 0 disables (the
        // default: send waits as long as the kernel does, which for a peer
        // holding a zero window is forever). With a bound, a send() that isn't
        // written and flushed in full within timeout-ms returns
        // Err("timeout: ...") and the connection is dropped, since part of the
        // data may have gone. It bounds the whole send, not a gap between
        // bytes: a slow reader whose answer takes longer than timeout-ms is cut
        // off too. Actor-wide, this actor only. Additive: actors that never
        // call it are unchanged.
        set-write-timeout: func(timeout-ms: u64) -> result<_, string>

        // Close a connection
        close: func(connection-id: string) -> result<_, string>

        // Close a listener
        close-listener: func(listener-id: string) -> result<_, string>

        // Upgrade an existing plain TCP connection to TLS as the server side.
        // Uses the server_tls cert/key configured on this handler, which needs
        // auto_handshake = false or accepted connections are already TLS. The actor
        // is expected to have already exchanged whatever protocol greeting
        // negotiates the upgrade (e.g. SMTP STARTTLS, IMAP STARTTLS).
        // After this returns Ok, send/receive on this connection-id flow
        // over TLS — same connection-id, encrypted bytes.
        //
        // On a passive connection this blocks until the handshake is done. On
        // an active one it returns at once and the read loop does the
        // handshake, so the actor never waits on a client: called from on-data,
        // the next on-data is decrypted. Bytes in chunks already delivered were
        // plain text, and the actor must discard anything it buffered. A
        // handshake that fails or takes over 10s ends in on-close with a reason
        // starting "tls:". Sends during the handshake fail.
        upgrade-to-tls-server: func(connection-id: string) -> result<_, string>

        // Upgrade an existing plain TCP connection to TLS as the client side.
        // server-name is the hostname used for SNI and cert verification.
        // Uses the client_tls config on this handler.
        upgrade-to-tls-client: func(connection-id: string, server-name: string) -> result<_, string>

        // The sha256 (hex) of the server's leaf certificate on a connection
        // this actor made with a client TLS handshake (connect with client_tls,
        // or upgrade-to-tls-client): what a CA-verified client signs over, as
        // a pinned one knows it beforehand. An error for a plain connection.
        peer-cert-sha256: func(connection-id: string) -> result<string, string>
    }
}
