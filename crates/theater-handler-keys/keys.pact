// Theater Keys Interface
//
// Signing, sealing and opening with keys the host holds. An actor names a key;
// it never sees one. Every call here is recorded on the actor's chain like any
// host call (names, inputs, signatures, sealed boxes, public keys and opened
// plaintexts), so nothing secret is ever an argument or a result. Secret
// randomness (a new key, seal's and webpush-encrypt's ephemeral keys and salt)
// is drawn in the host, never from the actor.
//
// Hashes, signatures and ed25519/x25519 public keys are lowercase hex; P-256
// public keys are base64url (uncompressed points), as Web Push writes them.
//
// Permissions (manifest [[handler]] type = "keys"): keys = [...], each a key
// name or a prefix ending in `*` ("*" alone is every key). No block, no keys.

interface keys {
    @package: string = "theater:simple"

    exports {
        // ed25519. key-new makes a key and returns its public key; it refuses a
        // name that exists. sign returns the 64-byte signature as hex.
        key-new: func(name: string) -> result<string, string>
        public: func(name: string) -> result<string, string>
        sign: func(name: string, data: list<u8>) -> result<string, string>
        // The ed25519 key names this actor is granted that exist, sorted.
        list: func() -> result<list<string>, string>

        // P-256 (VAPID). p256-sign is ECDSA over SHA-256 with an RFC 6979 nonce,
        // returned as the 64-byte r || s a JWT's ES256 signature is.
        p256-key-new: func(name: string) -> result<string, string>
        p256-public: func(name: string) -> result<string, string>
        p256-sign: func(name: string, data: list<u8>) -> result<list<u8>, string>
        // RFC 8291: a payload as one aes128gcm record for a push subscription
        // (its p256dh and auth, base64url), from an ephemeral key and salt.
        webpush-encrypt: func(p256dh: string, auth: string, payload: list<u8>) -> result<list<u8>, string>

        // X25519 sealed boxes: ephemeral public (32) || ChaCha20-Poly1305 with
        // its tag; anyone may seal to a public key, only its holder opens.
        x25519-key-new: func(name: string) -> result<string, string>
        x25519-public: func(name: string) -> result<string, string>
        seal: func(recipient: string, plaintext: list<u8>) -> result<list<u8>, string>
        open: func(name: string, sealed: list<u8>) -> result<list<u8>, string>

        // TOTP (RFC 6238: HMAC-SHA-1, 6 digits, 30 s steps): whether `code` is
        // the code for the secret `name`, now or one step either side. Answers
        // the step it matched, so a caller keeping the last step used can take
        // each code once. The secret is written by an admin (no verb makes
        // one, since showing it to a phone would put it on a chain).
        totp-check: func(name: string, code: string) -> result<u64, string>
    }
}
