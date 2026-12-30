//! # TCP Handler
//!
//! Provides raw TCP networking capabilities to WebAssembly actors in the Theater system.
//! This handler is deliberately minimal — it moves bytes across the boundary and leaves
//! all protocol complexity (framing, routing, addressing) to actor-space code.
//!
//! ## Connection Handoff
//!
//! Connections can be transferred between actors for the "accept and hand off" pattern:
//!
//! 1. Acceptor calls `accept()` - connection starts in PENDING state
//! 2. Acceptor spawns a worker actor
//! 3. Acceptor calls `transfer(conn_id, worker_id)` - atomically transfers and activates
//! 4. Worker receives `handle-connection` callback and can immediately send/receive
//!
//! This prevents race conditions where data arrives before the handoff completes.
//!
//! ## Connecting Without Waiting
//!
//! `connect()` holds the calling actor until the address answers or the connect
//! deadline passes (10 s by default). `connect-async()` returns the
//! connection's id at once, and `on-connect` gets the outcome under that id:
//! ok, and the connection is ready, or the error `connect()` would have given.
//! If the actor stops first, the connect is dropped and its socket closed.
//!
//! ## Data Modes (Erlang-style)
//!
//! Connections support three data modes via `set-active()`:
//!
//! - `"passive"` (default): Data received only via explicit `receive()` calls
//! - `"active"`: Data pushed to actor via `on-data` callback continuously
//! - `"once"`: Single `on-data` callback, then switches back to passive
//!
//! This matches Erlang/OTP's `{active, true/false/once}` socket options.
//!
//! `"active-tls"` is `"active"` for a server that upgrades to TLS at once (the
//! client speaks first): the upgrade is queued before the read loop starts, so
//! its first act is the handshake, bounded by the handshake timeout. Setting
//! `"active"` and then calling `upgrade-to-tls-server` from the same handler
//! races the loop's first read, which can take the client's ClientHello as
//! plain bytes; upgrading while passive handshakes inline, with no deadline,
//! inside the handler. An upgrade requested from `on-data` is safe in active
//! mode: the loop reads nothing more until `on-data` returns.
//!
//! ## TLS Support
//!
//! TLS can be enabled via manifest configuration:
//!
//! ```toml
//! [[handler]]
//! type = "tcp"
//!
//! [handler.client_tls]
//! enabled = true
//! # ca_cert = "/path/to/ca.pem"  # Optional custom CA
//! # skip_verify = false          # For development only
//! # pin_sha256 = "<64 hex>"      # Trust exactly this certificate (self-signed peers)
//!
//! [handler.server_tls]
//! enabled = true
//! cert = "/path/to/server.pem"
//! key = "/path/to/server-key.pem"
//! ```
//!
//! When TLS is configured, connections are automatically encrypted. The actor
//! code doesn't need to change - it uses the same `tcp-connect`, `tcp-listen`,
//! `tcp-read`, `tcp-write` interface.

mod stream;
mod tls;

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use stream::{UnifiedReadHalf, UnifiedStream, UnifiedWriteHalf};
use tls::TlsContext;

use theater::actor::handle::ActorHandle;
use theater::config::actor_manifest::HandlerConfig;
use theater::handler::{Handler, HandlerContext, SharedActorInstance};
use theater::id::TheaterId;
use theater::shutdown::ShutdownReceiver;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct TcpHandlerConfig {
    #[serde(default)]
    pub listen: Option<String>,
    /// Addresses `listen()` may bind, as `"host:port"` or `"host"` (any
    /// port). `None` = any address.
    #[serde(default)]
    pub allowed_listen: Option<Vec<String>>,
    /// Addresses `connect()` may reach, as `"host:port"` or `"host"` (any
    /// port). Hosts are compared as written: a name does not admit its IP.
    /// `None` = any address.
    #[serde(default)]
    pub allowed_connect: Option<Vec<String>>,
    #[serde(default)]
    pub max_connections: Option<u32>,
    /// TLS configuration for outbound client connections
    #[serde(default)]
    pub client_tls: Option<ClientTlsConfig>,
    /// TLS configuration for inbound server connections (listeners)
    #[serde(default)]
    pub server_tls: Option<ServerTlsConfig>,
    /// Close an active/once-mode connection whose read loop has received no
    /// bytes for this many seconds. `None` (default) keeps the current behaviour
    /// — a connection may stay open indefinitely. This is the post-handshake
    /// analogue of `TLS_HANDSHAKE_TIMEOUT`: it releases the FD held by a client
    /// that completes the handshake (or connects plaintext) and then holds the
    /// connection open sending nothing, guarding a public listener against
    /// slow-loris / idle-hold FD exhaustion. The deadline resets on every read,
    /// so it is an inactivity timeout, not an absolute connection lifetime.
    #[serde(default)]
    pub idle_timeout_secs: Option<u64>,
    /// Deadline for `connect()` to establish the TCP connection, in seconds.
    /// `None` (default) is `CONNECT_TIMEOUT` (10 s); `0` is no deadline. Without
    /// one, a peer that never answers the SYN holds the calling actor until
    /// the kernel gives up (minutes). The TLS handshake that may follow has its
    /// own deadline, `client_handshake_timeout_secs`. Per actor: it only
    /// bounds how long this actor waits.
    #[serde(default)]
    pub connect_timeout_secs: Option<u64>,
    /// Deadline for the client TLS handshake, in seconds: the one `connect()`
    /// does when `client_tls.auto_handshake` is set, and `upgrade-to-tls-client`.
    /// `None` (default) is `TLS_HANDSHAKE_TIMEOUT` (10 s, the server side's);
    /// `0` is no deadline. Without one, a server that accepts and then says
    /// nothing holds the calling actor indefinitely. A handshake that misses
    /// it closes the connection. Per actor, like `connect_timeout_secs`.
    #[serde(default)]
    pub client_handshake_timeout_secs: Option<u64>,
}

/// Split `"host:port"`, `"[v6]:port"`, `"host"` or `"[v6]"` into host and
/// port. A bare IPv6 address (more than one `:`) is all host. `None` if a
/// port is given but is not a number.
fn split_host_port(addr: &str) -> Option<(&str, Option<u16>)> {
    let (host, rest) = if addr.starts_with('[') {
        match addr.find(']') {
            Some(i) => (&addr[..=i], &addr[i + 1..]),
            None => return None,
        }
    } else if addr.matches(':').count() == 1 {
        let i = addr.find(':').unwrap();
        (&addr[..i], &addr[i..])
    } else {
        (addr, "")
    };
    match rest.strip_prefix(':') {
        Some(port) => port.parse().ok().map(|p| (host, Some(p))),
        None if rest.is_empty() => Some((host, None)),
        None => None,
    }
}

/// `entry` (an allowlist item) admits `addr`: the same host, ignoring case,
/// and the same port unless `entry` names none.
fn address_admits(entry: &str, addr: &str) -> bool {
    match (split_host_port(entry), split_host_port(addr)) {
        (Some((eh, ep)), Some((ah, ap))) => {
            eh.eq_ignore_ascii_case(ah) && (ep.is_none() || ep == ap)
        }
        _ => false,
    }
}

/// `addr` is admitted by `allowed` (`None` = any address).
fn check_address(allowed: &Option<Vec<String>>, op: &str, addr: &str) -> Result<(), Value> {
    match allowed {
        Some(list) if !list.iter().any(|e| address_admits(e, addr)) => Err(Value::String(format!(
            "permission denied: {op} to {addr} not allowed"
        ))),
        _ => Ok(()),
    }
}

/// Each entry of a child's list must be admitted by one of the spawner's
/// (a child entry with no port needs a spawner entry with none).
fn check_child_addresses(
    key: &str,
    spawner: &Option<Vec<String>>,
    child: &Option<Vec<String>>,
) -> Result<(), String> {
    let Some(allowed) = spawner else {
        return Ok(());
    };
    let Some(asked) = child else {
        return Err(format!(
            "{key} is unset (any address) but the spawner allows only {allowed:?}"
        ));
    };
    match asked
        .iter()
        .find(|e| !allowed.iter().any(|a| address_admits(a, e)))
    {
        Some(e) => Err(format!(
            "{key} entry {e:?} is not within the spawner's {allowed:?}"
        )),
        None => Ok(()),
    }
}

impl TcpHandlerConfig {
    /// A child's `[[handler]]` config may only narrow this (the spawner's):
    /// `allowed_listen` and `allowed_connect` within the spawner's;
    /// `max_connections` no higher; `listen` (not enforced) and
    /// `idle_timeout_secs` (set on state every tcp actor shares) unset or the
    /// spawner's; TLS cert, key and ca_cert (host files) only the spawner's
    /// own; `skip_verify` only if the spawner skips too. A child may drop
    /// either TLS block, and set `connect_timeout_secs` and
    /// `client_handshake_timeout_secs` to anything (they bound only its own
    /// waits).
    fn check_child(&self, child: &Self) -> Result<(), String> {
        check_child_addresses(
            "allowed_listen",
            &self.allowed_listen,
            &child.allowed_listen,
        )?;
        check_child_addresses(
            "allowed_connect",
            &self.allowed_connect,
            &child.allowed_connect,
        )?;
        if let Some(max) = self.max_connections {
            match child.max_connections {
                Some(n) if n <= max => {}
                Some(n) => return Err(format!("max_connections {n} exceeds the spawner's {max}")),
                None => {
                    return Err(format!(
                        "max_connections is unset (unlimited) but the spawner's is {max}"
                    ))
                }
            }
        }
        if let Some(ref listen) = child.listen {
            if self.listen.as_ref() != Some(listen) {
                return Err(format!(
                    "listen {listen:?} differs from the spawner's {:?}",
                    self.listen
                ));
            }
        }
        if let Some(secs) = child.idle_timeout_secs {
            if self.idle_timeout_secs != Some(secs) {
                return Err(format!(
                    "idle_timeout_secs {secs} differs from the spawner's {:?} (it applies to every tcp actor)",
                    self.idle_timeout_secs
                ));
            }
        }
        if let Some(ref tls) = child.client_tls {
            let theirs = self.client_tls.as_ref();
            if let Some(ref ca) = tls.ca_cert {
                if theirs.and_then(|t| t.ca_cert.as_ref()) != Some(ca) {
                    return Err(format!(
                        "client_tls.ca_cert {ca:?} is not the spawner's {:?}",
                        theirs.and_then(|t| t.ca_cert.as_ref())
                    ));
                }
            }
            if tls.skip_verify && !theirs.is_some_and(|t| t.skip_verify) {
                return Err(
                    "client_tls.skip_verify = true but the spawner verifies certificates"
                        .to_string(),
                );
            }
        }
        if let Some(ref tls) = child.server_tls {
            let theirs = self.server_tls.as_ref();
            if theirs.map(|t| (&t.cert, &t.key)) != Some((&tls.cert, &tls.key)) {
                return Err(format!(
                    "server_tls cert {:?} and key {:?} are not the spawner's {:?}",
                    tls.cert,
                    tls.key,
                    theirs.map(|t| (&t.cert, &t.key))
                ));
            }
        }
        Ok(())
    }
}

/// TLS configuration for outbound client connections
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ClientTlsConfig {
    /// Whether TLS is enabled for client connections
    #[serde(default)]
    pub enabled: bool,
    /// Optional path to a custom CA certificate file (PEM format)
    #[serde(default)]
    pub ca_cert: Option<PathBuf>,
    /// Skip certificate verification (for development only!)
    #[serde(default)]
    pub skip_verify: bool,
    /// Trust exactly one certificate: the SHA-256 of its DER, 64 hex. For a
    /// peer with a self-signed certificate. The handshake signature is still
    /// checked against that certificate's key; its name, address and expiry
    /// are not (the pin decides). With `skip_verify` or `ca_cert` it is a
    /// config error, so no combination falls back to accepting any certificate.
    #[serde(default)]
    pub pin_sha256: Option<String>,
    /// Automatically perform a TLS handshake when `connect()` is called.
    /// True (default) keeps the existing behaviour — every outbound connection
    /// is encrypted. Set to false for STARTTLS-style protocols where the
    /// actor wants a plain TCP connection initially and will call
    /// `upgrade-to-tls-client` after negotiating the upgrade.
    #[serde(default = "default_true")]
    pub auto_handshake: bool,
}

fn default_true() -> bool {
    true
}

/// TLS configuration for inbound server connections (listeners)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ServerTlsConfig {
    /// Whether TLS is enabled for server listeners
    #[serde(default)]
    pub enabled: bool,
    /// Path to the server certificate file (PEM format)
    pub cert: PathBuf,
    /// Path to the server private key file (PEM format)
    pub key: PathBuf,
    /// Whether to TLS-handshake automatically on accept. False keeps accepted
    /// connections plain until an explicit upgrade-to-tls-server (STARTTLS-style
    /// protocols); true is implicit TLS.
    #[serde(default = "default_true")]
    pub auto_handshake: bool,
}

use theater::pack_bridge::{
    pact_result_host_fn, parse_pact, InterfaceImpl, TypeHash, Value, ValueType,
};

/// Maximum time a server-side TLS handshake may take before the connection is
/// dropped. Runs inside the per-connection accept task (never on the accept
/// loop itself), so a slow-loris or malformed client can only pin its own task,
/// and only until this deadline fires.
const TLS_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// `listen` and `connect` refuse while the configured TLS couldn't be built,
/// rather than listen or connect in plaintext.
fn refuse_broken_tls(tls_error: &Option<String>, verb: &str) -> Result<(), Value> {
    match tls_error {
        Some(e) => Err(Value::String(format!(
            "TLS is configured but unusable ({e}); refusing to {verb}"
        ))),
        None => Ok(()),
    }
}

/// Default deadline for an outbound `connect()` (`connect_timeout_secs`).
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// A configured deadline in seconds: `None` is `default`, `0` is none.
fn deadline_secs(secs: Option<u64>, default: std::time::Duration) -> Option<std::time::Duration> {
    match secs {
        None => Some(default),
        Some(0) => None,
        Some(s) => Some(std::time::Duration::from_secs(s)),
    }
}

/// Open a TCP connection to `address`, giving up after `deadline` (if any).
async fn connect_within(
    address: &str,
    deadline: Option<std::time::Duration>,
) -> Result<TcpStream, String> {
    let connect = TcpStream::connect(address);
    match deadline {
        None => connect.await.map_err(|e| e.to_string()),
        Some(d) => match tokio::time::timeout(d, connect).await {
            Ok(r) => r.map_err(|e| e.to_string()),
            Err(_) => Err(format!(
                "timeout: connect to {} not done within {}ms",
                address,
                d.as_millis()
            )),
        },
    }
}

/// The sha256 (hex) of the leaf certificate the server presented in this
/// client TLS session: what root's way in and hosts sign over, now that a
/// CA-verified client doesn't know it in advance as a pinned one does (0325).
fn peer_cert_sha256(tls: &tokio_rustls::client::TlsStream<TcpStream>) -> Option<String> {
    use sha2::Digest;
    let leaf = tls.get_ref().1.peer_certificates()?.first()?;
    Some(
        sha2::Sha256::digest(leaf.as_ref())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    )
}

/// The client side of a TLS handshake over `tcp`, giving up after `deadline`
/// (if any). On any error `tcp` is dropped, which closes the connection.
async fn client_handshake_within(
    connector: &tokio_rustls::TlsConnector,
    server_name: rustls::pki_types::ServerName<'static>,
    tcp: TcpStream,
    deadline: Option<std::time::Duration>,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, String> {
    let handshake = connector.connect(server_name, tcp);
    match deadline {
        None => handshake.await.map_err(|e| e.to_string()),
        Some(d) => match tokio::time::timeout(d, handshake).await {
            Ok(r) => r.map_err(|e| e.to_string()),
            Err(_) => Err(format!(
                "timeout: TLS handshake not done within {}ms; connection closed",
                d.as_millis()
            )),
        },
    }
}

// ============================================================================
// Interface Declarations
// ============================================================================

/// Drops at scope exit and emits a `phase=... elapsed_ms=...` debug line.
/// One line per host fn invocation, regardless of which return path was
/// taken (incl. `?` short-circuits).
struct PhaseLog {
    name: &'static str,
    start: Instant,
}

impl PhaseLog {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            start: Instant::now(),
        }
    }
}

impl Drop for PhaseLog {
    fn drop(&mut self) {
        debug!(
            phase = self.name,
            elapsed_ms = self.start.elapsed().as_millis() as u64,
            "tcp phase complete",
        );
    }
}

/// Embedded tcp.pact file content
const TCP_PACT: &str = include_str!("../tcp.pact");

/// Declare the theater:simple/tcp interface from the pact file.
fn tcp_interface() -> InterfaceImpl {
    let pact = parse_pact(TCP_PACT).expect("embedded tcp.pact should be valid");
    InterfaceImpl::from_pact(&pact)
}

// ============================================================================
// Connection State
// ============================================================================

/// State of a connection in its lifecycle
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionState {
    /// Connection accepted but not yet activated - no data operations allowed
    Pending,
    /// Connection is active - send/receive allowed
    Active,
}

/// Data mode for receiving data (Erlang-style)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DataMode {
    /// Data only received via explicit receive() calls
    Passive,
    /// Data pushed to on-data callback continuously
    Active,
    /// Receive one chunk via on-data, then switch to Passive
    Once,
}

/// Represents the stream state based on data mode
enum StreamState {
    /// Full stream available for passive mode operations
    Full(Box<UnifiedStream>),
    /// Only write half available - read half taken by active mode task
    WriteOnly(UnifiedWriteHalf),
    /// Connection closed or stream taken
    Closed,
}

impl StreamState {
    /// Whether the underlying stream is encrypted (TLS).
    ///
    /// Returns `None` only when the stream is `Closed` (torn down or taken) —
    /// there is no stream left to report on. `Full` and `WriteOnly` both carry
    /// the live variant, so encryption is answerable in either data mode.
    fn is_tls(&self) -> Option<bool> {
        match self {
            StreamState::Full(s) => Some(s.is_tls()),
            StreamState::WriteOnly(w) => Some(w.is_tls()),
            StreamState::Closed => None,
        }
    }
}

/// A tracked TCP connection with ownership and state.
///
/// `stream` is wrapped in `Arc<Mutex<...>>` so the outer connections map
/// mutex is only held briefly for lookup/metadata. The actual I/O acquires
/// the per-connection lock — this lets two actors do I/O on different
/// connections in parallel, which is essential for any flow where the
/// runtime hosts both sides of a TCP conversation (e.g. an outbound SMTP
/// client talking to a local SMTP server in the same theater instance).
struct ConnectionEntry {
    stream: Arc<Mutex<StreamState>>,
    peer_addr: SocketAddr,
    origin: ConnOrigin,
    owner: TheaterId,
    state: ConnectionState,
    data_mode: DataMode,
    /// Ends this connection's read loop, once it is active (a child of the
    /// actor's token). The read loop holds the read half, and a TLS stream's
    /// halves share one socket, so dropping the write half alone leaves the
    /// socket open: a timed-out send cancels this too (0322).
    reader: Option<CancellationToken>,
    /// The sha256 (hex) of the server's leaf certificate, for a connection this
    /// actor made with a client TLS handshake (`peer-cert-sha256`, 0325).
    peer_cert_sha256: Option<String>,
}

/// The address a connection was made against, as the actor wrote it:
/// checked against a `transfer` target's allowlists.
#[derive(Debug, Clone)]
enum ConnOrigin {
    /// `connect(address)`.
    Connected(String),
    /// Accepted on `listen(address)`.
    Accepted(Arc<str>),
}

/// An actor's tcp allowlists, as a `transfer` target.
struct TcpReceiver {
    allowed_listen: Option<Vec<String>>,
    allowed_connect: Option<Vec<String>>,
}

/// A tracked TCP listener with ownership
struct ListenerEntry {
    listener: TcpListener,
    address: Arc<str>,
    owner: TheaterId,
}

/// Shared TCP state across all actor instances.
///
/// This state is shared via Arc, so all TcpHandler instances in a Theater
/// runtime see the same connections and listeners. This enables connection
/// transfer between actors.
/// `None` → `0` (disabled); `Some(d)` → its whole milliseconds, saturated into
/// `u64`. Inverse of the `0 == disabled` convention used by `idle_timeout_ms`.
fn duration_to_ms(d: Option<std::time::Duration>) -> u64 {
    d.map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

/// One actor's own I/O bounds, set by its `set-read-timeout` and
/// `set-write-timeout` verbs. Each handler instance (one per actor) gets a
/// fresh one in `create_instance`, so an actor's bounds never reach another
/// actor. They used to live on [`SharedTcpState`], which every instance
/// shares for connection transfer, so one actor's `set-read-timeout` changed
/// every actor's reads (last writer wins), though tcp.pact says actor-wide.
/// `0` ms = disabled (block indefinitely, the historic default).
#[derive(Default)]
struct InstanceTimeouts {
    read_ms: AtomicU64,
    write_ms: AtomicU64,
}

impl InstanceTimeouts {
    fn get(v: &AtomicU64) -> Option<std::time::Duration> {
        match v.load(Ordering::Relaxed) {
            0 => None,
            ms => Some(std::time::Duration::from_millis(ms)),
        }
    }
    /// The passive-`receive()` bound, read once per call.
    fn read(&self) -> Option<std::time::Duration> {
        Self::get(&self.read_ms)
    }
    /// The `send()` bound, read once per call.
    fn write(&self) -> Option<std::time::Duration> {
        Self::get(&self.write_ms)
    }
    fn set_read(&self, d: Option<std::time::Duration>) {
        self.read_ms.store(duration_to_ms(d), Ordering::Relaxed);
    }
    fn set_write(&self, d: Option<std::time::Duration>) {
        self.write_ms.store(duration_to_ms(d), Ordering::Relaxed);
    }
}

/// `write_all` then `flush` (a TLS stream may keep the last records buffered
/// until flushed), bounded: with `Some(d)`, a send not done within `d` gives
/// `Err(SendFailure::Timeout)` instead of holding the actor while the peer
/// doesn't read (a zero window, which the kernel never times out). It bounds
/// the whole send, not a gap between bytes, so a slow reader is cut off too
/// once one send takes longer than `d`. Some of the data may have gone, so the
/// connection must not be used again (`send_bounded` drops it).
async fn write_all_bounded<W: tokio::io::AsyncWrite + Unpin + ?Sized>(
    w: &mut W,
    data: &[u8],
    bound: Option<std::time::Duration>,
) -> Result<(), SendFailure> {
    let send = async {
        w.write_all(data).await?;
        w.flush().await
    };
    match bound {
        None => send.await.map_err(|e| SendFailure::Io(e.to_string())),
        Some(d) => match tokio::time::timeout(d, send).await {
            Ok(r) => r.map_err(|e| SendFailure::Io(e.to_string())),
            Err(_) => Err(SendFailure::Timeout),
        },
    }
}

/// Why a bounded write failed: the bound ran out (some data may have gone), or
/// an I/O error.
#[derive(Debug, PartialEq)]
enum SendFailure {
    Timeout,
    Io(String),
}

/// One `send`'s I/O under the actor's write bound, which covers waiting for the
/// stream's lock as well as the write itself (a passive `receive` with no read
/// timeout can hold that lock indefinitely).
/// - Lock not had in time: `Err("timeout: ...")`, nothing written, the
///   connection left as it was.
/// - Write timed out: part of the data may have gone, so the stream is set
///   Closed and dropped at once, with no graceful TLS shutdown (that would wait
///   to flush the very records the peer isn't reading, #264's hang), and the
///   connection is removed, never left half-written for a later send.
async fn send_bounded(
    st: &Arc<SharedTcpState>,
    conn_id: u64,
    stream_arc: &Arc<Mutex<StreamState>>,
    data: &[u8],
    bound: Option<std::time::Duration>,
) -> Result<(), Value> {
    let deadline = bound.map(|d| tokio::time::Instant::now() + d);
    let mut stream_guard = match deadline {
        None => stream_arc.lock().await,
        Some(t) => match tokio::time::timeout_at(t, stream_arc.lock()).await {
            Ok(g) => g,
            Err(_) => {
                return Err(Value::String(format!(
                    "timeout: connection {} stayed busy for {}ms; nothing was sent",
                    conn_id,
                    bound.unwrap_or_default().as_millis()
                )))
            }
        },
    };
    let left = deadline.map(|t| t.saturating_duration_since(tokio::time::Instant::now()));
    let written = match &mut *stream_guard {
        StreamState::Full(stream) => write_all_bounded(stream.as_mut(), data, left).await,
        StreamState::WriteOnly(write_half) => write_all_bounded(write_half, data, left).await,
        StreamState::Closed => {
            return Err(Value::String(format!("Connection {} is closed", conn_id)));
        }
    };
    match written {
        Ok(()) => Ok(()),
        Err(SendFailure::Io(e)) => Err(Value::String(e)),
        Err(SendFailure::Timeout) => {
            // drop the stream now (no shutdown), then forget the connection; the
            // stream lock is released before the map's, as everywhere else
            *stream_guard = StreamState::Closed;
            drop(stream_guard);
            let removed = st.connections.lock().await.remove(&conn_id);
            // An active connection's read loop still holds the read half, which
            // keeps the socket open: end it too, so the socket closes, the peer
            // sees the close and the fd is freed (0322).
            if let Some(reader) = removed.and_then(|e| e.reader) {
                reader.cancel();
            }
            Err(Value::String(format!(
                "timeout: the send wasn't done within {}ms; connection {} closed",
                bound.unwrap_or_default().as_millis(),
                conn_id
            )))
        }
    }
}

struct SharedTcpState {
    connections: Mutex<HashMap<u64, ConnectionEntry>>,
    listeners: Mutex<HashMap<u64, ListenerEntry>>,
    next_id: AtomicU64,
    max_connections: Option<u32>,
    /// Inactivity timeout for active/once-mode read loops (from
    /// `TcpHandlerConfig::idle_timeout_secs`), in milliseconds; `0` = no idle
    /// timeout. Stored as an atomic because this state is shared across every
    /// actor on the handler (for connection transfer), so a per-actor manifest
    /// value is applied here by `create_instance` AFTER the template built the
    /// state — see [`SharedTcpState::set_idle_timeout`].
    idle_timeout_ms: AtomicU64,
    /// Per active-`listen()` accept loop: `listener_id -> (owner, JoinHandle)`.
    /// `listen()` moves the `TcpListener` into a detached accept-loop task, so
    /// the socket fd lives ONLY in that task — it is NOT in `listeners` (that
    /// map is the manual `accept()` path). On actor shutdown the handler cancels
    /// the loop and JOINs its handle here so the `TcpListener` is provably
    /// dropped (fd released) before the handler acks shutdown — otherwise a
    /// stop-then-spawn (e.g. supervisor restart) rebinds the port before the fd
    /// is freed → EADDRINUSE.
    accept_tasks: Mutex<HashMap<u64, (TheaterId, tokio::task::JoinHandle<()>)>>,
    /// TLS upgrades requested on active-mode connections, waiting for their read
    /// loop: `conn_id -> acceptor`. The loop owns the read half, so it does the
    /// handshake, and the actor never waits on a client.
    tls_upgrades: Mutex<HashMap<u64, tokio_rustls::TlsAcceptor>>,
    /// Bumped after each insert into `tls_upgrades`, to wake read loops that
    /// are blocked in a read.
    tls_upgrades_changed: tokio::sync::watch::Sender<u64>,
    /// Each actor with this handler and its allowlists, so `transfer` can
    /// refuse a target that could not have made the connection itself.
    receivers: std::sync::Mutex<HashMap<TheaterId, TcpReceiver>>,
    /// Accept errors that backed an accept loop off, since the handler started
    /// (0289): what the out-of-descriptors test counts.
    accept_errors: AtomicU64,
}

impl SharedTcpState {
    fn new(max_connections: Option<u32>, idle_timeout: Option<std::time::Duration>) -> Self {
        Self {
            connections: Mutex::new(HashMap::new()),
            listeners: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            max_connections,
            idle_timeout_ms: AtomicU64::new(duration_to_ms(idle_timeout)),
            accept_tasks: Mutex::new(HashMap::new()),
            tls_upgrades: Mutex::new(HashMap::new()),
            tls_upgrades_changed: tokio::sync::watch::channel(0).0,
            receivers: std::sync::Mutex::new(HashMap::new()),
            accept_errors: AtomicU64::new(0),
        }
    }

    /// `target` may take a connection made against `origin`: it has this
    /// handler, and its allowlist for that kind of address admits it.
    fn check_receiver(&self, target: TheaterId, origin: &ConnOrigin) -> Result<(), Value> {
        let receivers = self.receivers.lock().unwrap();
        let checked = match receivers.get(&target) {
            None => Err(Value::String("has no tcp handler".into())),
            Some(r) => match origin {
                ConnOrigin::Connected(a) => check_address(&r.allowed_connect, "connect", a),
                ConnOrigin::Accepted(a) => check_address(&r.allowed_listen, "listen", a),
            },
        };
        checked.map_err(|e| match e {
            Value::String(e) => Value::String(format!("transfer refused: target {target}: {e}")),
            e => e,
        })
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Current inactivity timeout, or `None` if disabled. Read once per read
    /// loop when a connection activates.
    fn idle_timeout(&self) -> Option<std::time::Duration> {
        match self.idle_timeout_ms.load(Ordering::Relaxed) {
            0 => None,
            ms => Some(std::time::Duration::from_millis(ms)),
        }
    }

    /// Set (or clear) the shared inactivity timeout. Called from
    /// `create_instance` when an actor's manifest provides `idle_timeout_secs`.
    /// Because the state is shared per-runtime, this is a coarse, runtime-wide
    /// knob (the last actor to configure it wins); for per-listener control a
    /// `listen()` option would be needed (that is an ABI change, deferred).
    fn set_idle_timeout(&self, idle_timeout: Option<std::time::Duration>) {
        self.idle_timeout_ms
            .store(duration_to_ms(idle_timeout), Ordering::Relaxed);
    }

    async fn check_connection_limit(&self) -> Result<(), Value> {
        if let Some(max) = self.max_connections {
            let count = self.connections.lock().await.len();
            if count >= max as usize {
                return Err(Value::String(format!(
                    "Connection limit reached ({}/{})",
                    count, max
                )));
            }
        }
        Ok(())
    }
}

// ============================================================================
// Handler Implementation
// ============================================================================

/// Handler for providing raw TCP networking access to WebAssembly actors.
#[derive(Clone)]
pub struct TcpHandler {
    config: TcpHandlerConfig,
    /// Shared state across all handler instances - enables connection transfer
    shared_state: Arc<SharedTcpState>,
    /// Actor ID for this handler instance - set during setup
    actor_id: Arc<std::sync::Mutex<Option<TheaterId>>>,
    /// Actor handle for calling export functions (set in setup, used by listen)
    actor_handle: Arc<std::sync::Mutex<Option<ActorHandle>>>,
    /// Cancellation token for spawned background tasks
    cancellation_token: CancellationToken,
    /// TLS context for encrypted connections (shared across clones)
    tls_context: Arc<Option<TlsContext>>,
    /// Why the configured TLS could not be built (an unreadable certificate,
    /// say). While set, `listen` and `connect` refuse rather than run in
    /// plaintext where the config asked for TLS.
    tls_error: Option<String>,
    /// This actor's own read and write bounds (never shared between actors)
    timeouts: Arc<InstanceTimeouts>,
}

/// The TLS context `config` asks for, or why it can't be built. A failure is
/// kept, never turned into plaintext: `listen` and `connect` refuse while it
/// stands.
fn build_tls(config: &TcpHandlerConfig) -> (Arc<Option<TlsContext>>, Option<String>) {
    match TlsContext::from_config(config) {
        Ok(ctx) => (Arc::new(ctx), None),
        Err(e) => {
            error!(
                "Failed to build TLS context: {}. listen and connect will refuse.",
                e
            );
            (Arc::new(None), Some(e.to_string()))
        }
    }
}

impl TcpHandler {
    pub fn new(config: TcpHandlerConfig) -> Self {
        let (tls_context, tls_error) = build_tls(&config);

        let idle_timeout = config.idle_timeout_secs.map(std::time::Duration::from_secs);

        Self {
            config,
            shared_state: Arc::new(SharedTcpState::new(None, idle_timeout)),
            actor_id: Arc::new(std::sync::Mutex::new(None)),
            actor_handle: Arc::new(std::sync::Mutex::new(None)),
            cancellation_token: CancellationToken::new(),
            tls_context,
            tls_error,
            timeouts: Arc::new(InstanceTimeouts::default()),
        }
    }

    /// Get the interface declarations for this handler.
    pub fn interfaces(&self) -> Vec<InterfaceImpl> {
        vec![tcp_interface()]
    }
}

// ── Value parsing helpers ─────────────────────────────────────────────────

fn parse_string(input: &Value) -> Result<String, Value> {
    match input {
        Value::String(s) => Ok(s.clone()),
        Value::Tuple(fields) if fields.len() == 1 => match &fields[0] {
            Value::String(s) => Ok(s.clone()),
            _ => Err(Value::String("Expected string".to_string())),
        },
        _ => Err(Value::String("Expected string".to_string())),
    }
}

fn parse_two_strings(input: &Value) -> Result<(String, String), Value> {
    match input {
        Value::Tuple(fields) if fields.len() == 2 => {
            let a = match &fields[0] {
                Value::String(s) => s.clone(),
                _ => return Err(Value::String("Expected string for first arg".to_string())),
            };
            let b = match &fields[1] {
                Value::String(s) => s.clone(),
                _ => return Err(Value::String("Expected string for second arg".to_string())),
            };
            Ok((a, b))
        }
        _ => Err(Value::String("Expected tuple (string, string)".to_string())),
    }
}

fn parse_string_and_bytes(input: &Value) -> Result<(String, Vec<u8>), Value> {
    match input {
        Value::Tuple(fields) if fields.len() == 2 => {
            let id = match &fields[0] {
                Value::String(s) => s.clone(),
                _ => return Err(Value::String("Expected string for id".to_string())),
            };
            let data = match &fields[1] {
                Value::Bytes(b) => b.clone(),
                Value::List { items, .. } => items
                    .iter()
                    .filter_map(|v| match v {
                        Value::U8(b) => Some(*b),
                        _ => None,
                    })
                    .collect::<Vec<u8>>(),
                _ => return Err(Value::String("Expected list<u8> for data".to_string())),
            };
            Ok((id, data))
        }
        _ => Err(Value::String("Expected tuple (id, data)".to_string())),
    }
}

fn parse_string_and_u32(input: &Value) -> Result<(String, u32), Value> {
    match input {
        Value::Tuple(fields) if fields.len() == 2 => {
            let id = match &fields[0] {
                Value::String(s) => s.clone(),
                _ => return Err(Value::String("Expected string for id".to_string())),
            };
            let n = match &fields[1] {
                Value::U32(n) => *n,
                _ => return Err(Value::String("Expected u32".to_string())),
            };
            Ok((id, n))
        }
        _ => Err(Value::String("Expected tuple (id, u32)".to_string())),
    }
}

fn parse_u64(input: &Value) -> Result<u64, Value> {
    match input {
        Value::U64(n) => Ok(*n),
        Value::Tuple(fields) if fields.len() == 1 => match &fields[0] {
            Value::U64(n) => Ok(*n),
            _ => Err(Value::String("Expected u64".to_string())),
        },
        _ => Err(Value::String("Expected u64".to_string())),
    }
}

/// One passive `receive()` read, interruptible on shutdown and optionally
/// bounded by `read_timeout`. Returns the byte count (0 = EOF) on success, or:
/// - `Err("Connection closed: actor shutting down")` if the handler is
///   cancelling (shutdown),
/// - `Err("timeout: no data within <ms>ms")` if `read_timeout` is `Some` and no
///   bytes arrive within it — the `"timeout:"` prefix lets a guest tell this
///   apart from a hard I/O error (and from EOF, which is `Ok(0)`) and recover
///   per-request instead of wedging a sequential actor on a stalled peer.
///
/// When `read_timeout` is `None` the timeout branch is a never-ready future, so
/// the read blocks indefinitely — the historic default, byte-for-byte.
async fn read_once_bounded<R: tokio::io::AsyncRead + Unpin>(
    stream: &mut R,
    buf: &mut [u8],
    read_timeout: Option<std::time::Duration>,
    cancel: &CancellationToken,
    conn_id: u64,
) -> Result<usize, Value> {
    use tokio::io::AsyncReadExt;
    let timeout_fut = async {
        match read_timeout {
            Some(d) => tokio::time::sleep(d).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(timeout_fut);
    tokio::select! {
        result = stream.read(buf) => result.map_err(|e| Value::String(e.to_string())),
        _ = cancel.cancelled() => {
            info!("TCP receive cancelled due to shutdown, conn={}", conn_id);
            Err(Value::String("Connection closed: actor shutting down".to_string()))
        }
        _ = &mut timeout_fut => {
            let ms = read_timeout.map(|d| d.as_millis()).unwrap_or(0);
            debug!("tcp receive timed out conn={} after {}ms", conn_id, ms);
            Err(Value::String(format!("timeout: no data within {}ms", ms)))
        }
    }
}

fn id_to_string(id: u64) -> String {
    id.to_string()
}

fn string_to_id(s: &str) -> Result<u64, Value> {
    s.parse::<u64>()
        .map_err(|_| Value::String(format!("Invalid id: {}", s)))
}

/// Remove a connection from the shared map and gracefully shut down its
/// stream. Mirrors the `close` host function's teardown, but takes no owner
/// argument — it is used on error/crash cleanup paths (e.g. a detached
/// `handle-connection-transfer` that failed) where we just want the
/// connection gone regardless of who owns it. Errors are non-fatal.
async fn close_and_remove_connection(st: &Arc<SharedTcpState>, conn_id: u64) {
    let stream_arc = {
        let mut connections = st.connections.lock().await;
        match connections.remove(&conn_id) {
            Some(entry) => entry.stream,
            None => return, // already gone
        }
    };

    let mut guard = stream_arc.lock().await;
    let taken = std::mem::replace(&mut *guard, StreamState::Closed);
    drop(guard);
    let shutdown_result = match taken {
        StreamState::Full(mut s) => Some(AsyncWriteExt::shutdown(&mut *s).await),
        StreamState::WriteOnly(mut w) => Some(AsyncWriteExt::shutdown(&mut w).await),
        StreamState::Closed => None,
    };
    match shutdown_result {
        Some(Ok(())) => debug!("tcp cleanup conn={} (graceful shutdown ok)", conn_id),
        Some(Err(e)) => warn!("tcp cleanup conn={} shutdown error: {}", conn_id, e),
        None => debug!("tcp cleanup conn={} (already closed)", conn_id),
    }
}

/// The first wait after a failed accept, its cap, and how often a failure that
/// lasts is logged again (0289).
const ACCEPT_BACKOFF_FIRST: std::time::Duration = std::time::Duration::from_millis(10);
const ACCEPT_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_secs(1);
const ACCEPT_ERROR_NOTE_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// What to log for a failed accept: the first of an episode, a reminder while
/// it lasts (at most every [`ACCEPT_ERROR_NOTE_EVERY`]), or nothing.
#[derive(Debug, PartialEq)]
enum AcceptNote {
    Started,
    Ongoing,
    Quiet,
}

/// Backoff for an accept loop whose `accept()` fails (0289). Out of file
/// descriptors (EMFILE/ENFILE), every accept fails at once, so retrying at once
/// spins a core and floods the log: 80 million lines in 13 minutes on
/// 2026-11-17, and on server2 an old supervisor's syslog filled the disk. So
/// wait 10 ms, doubling to 1 s, until an accept succeeds; log an episode's first
/// error, a reminder at most once a minute, and its count when it ends.
#[derive(Debug, Default)]
struct AcceptBackoff {
    delay: Option<std::time::Duration>,
    errors: u64,
    since: Option<std::time::Instant>,
    noted: Option<std::time::Instant>,
}

impl AcceptBackoff {
    /// An accept failed at `now`: how long to wait before the next, and what to log.
    fn failed(&mut self, now: std::time::Instant) -> (std::time::Duration, AcceptNote) {
        self.errors += 1;
        let delay = match self.delay {
            None => ACCEPT_BACKOFF_FIRST,
            Some(d) => (d * 2).min(ACCEPT_BACKOFF_MAX),
        };
        self.delay = Some(delay);
        let note = match self.noted {
            None => {
                self.since = Some(now);
                AcceptNote::Started
            }
            Some(at) if now.duration_since(at) >= ACCEPT_ERROR_NOTE_EVERY => AcceptNote::Ongoing,
            Some(_) => return (delay, AcceptNote::Quiet),
        };
        self.noted = Some(now);
        (delay, note)
    }

    /// An accept succeeded at `now`: the episode it ends (its error count and
    /// length), if one was running.
    fn succeeded(&mut self, now: std::time::Instant) -> Option<(u64, std::time::Duration)> {
        let ended = self
            .since
            .map(|since| (self.errors, now.duration_since(since)));
        *self = Self::default();
        ended
    }
}

/// An accept error that belongs to one incoming connection (aborted or reset
/// before it was accepted, or an interrupted call): the listener is fine, so
/// retry at once.
fn accept_error_is_per_connection(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::Interrupted
    )
}

/// Stop `actor_id`'s listener: the port is free when this returns. `listen`
/// gives the socket to its accept loop, so ending that task is what closes it.
/// The loop awaits nothing but the next accept or a backoff, so aborting it
/// loses no accepted connection, and joining it doesn't wait on the actor,
/// which is busy making this call.
async fn close_listener(
    st: &SharedTcpState,
    actor_id: TheaterId,
    listener_id: u64,
) -> Result<(), Value> {
    let accept_loop = {
        let mut accept_tasks = st.accept_tasks.lock().await;
        match accept_tasks.get(&listener_id) {
            None => {
                return Err(Value::String(format!(
                    "Listener not found: {}",
                    id_to_string(listener_id)
                )))
            }
            Some((owner, _)) if *owner != actor_id => {
                return Err(Value::String(format!(
                    "Listener {} not owned by this actor",
                    id_to_string(listener_id)
                )))
            }
            Some(_) => accept_tasks.remove(&listener_id).expect("just found").1,
        }
    };
    accept_loop.abort();
    let _ = accept_loop.await; // a JoinError: it was aborted
    Ok(())
}

/// Background accept loop for a `listen`ing socket. Factored out of the `listen`
/// closure so it can be unit-tested directly.
///
/// The loop only ever awaits `listener.accept()` and a cancellation signal.
/// Everything per-connection — the TLS handshake, the map insert, and the
/// `handle-connection` dispatch — is handed to a detached task via
/// [`handle_accepted_connection`]. This is the whole point of the restructure:
/// the TLS handshake used to run inline here, so a slow or malformed client
/// stalled the handshake and wedged every subsequent accept (a bad handshake
/// stalled prod for ~90s). Now a bad handshake only ties up its own task.
#[allow(clippy::too_many_arguments)]
async fn run_accept_loop(
    listener: TcpListener,
    listener_id: u64,
    listen_addr: Arc<str>,
    cancel_token: CancellationToken,
    tls_ctx: Arc<Option<TlsContext>>,
    st: Arc<SharedTcpState>,
    actor_id: TheaterId,
    actor_handle: ActorHandle,
    handshake_timeout: std::time::Duration,
) {
    info!("TCP accept loop started for listener={}", listener_id);
    let mut backoff = AcceptBackoff::default();

    loop {
        tokio::select! {
            _ = cancel_token.cancelled() => {
                info!("TCP accept loop cancelled for listener={}", listener_id);
                break;
            }
            result = listener.accept() => {
                match result {
                    Ok((tcp_stream, peer_addr)) => {
                        if let Some((errors, took)) = backoff.succeeded(std::time::Instant::now()) {
                            warn!(
                                "TCP accept recovered on listener={} after {} errors in {:?}",
                                listener_id, errors, took
                            );
                        }
                        // Assign the conn id here (a cheap atomic bump) so the
                        // "accepted" log stays in accept order, then hand the rest
                        // off to a detached task and immediately loop back to
                        // accept(). The accept loop must never await anything that
                        // a remote peer can stall.
                        let conn_id = st.next_id();
                        info!(
                            "tcp accepted conn={} from {} on listener={}",
                            conn_id, peer_addr, listener_id
                        );
                        tokio::spawn(handle_accepted_connection(
                            conn_id,
                            tcp_stream,
                            peer_addr,
                            listen_addr.clone(),
                            tls_ctx.clone(),
                            st.clone(),
                            actor_id,
                            actor_handle.clone(),
                            handshake_timeout,
                        ));
                    }
                    Err(e) if accept_error_is_per_connection(&e) => {
                        debug!("TCP accept on listener={}: one connection failed: {}", listener_id, e);
                    }
                    Err(e) => {
                        st.accept_errors.fetch_add(1, Ordering::Relaxed);
                        let (delay, note) = backoff.failed(std::time::Instant::now());
                        match note {
                            AcceptNote::Started => error!(
                                "TCP accept error on listener={}: {}; backing off (up to {:?} between tries) until an accept succeeds",
                                listener_id, e, ACCEPT_BACKOFF_MAX
                            ),
                            AcceptNote::Ongoing => error!(
                                "TCP accept still failing on listener={}: {} ({} errors so far)",
                                listener_id, e, backoff.errors
                            ),
                            AcceptNote::Quiet => {}
                        }
                        tokio::select! {
                            _ = cancel_token.cancelled() => {
                                info!("TCP accept loop cancelled for listener={}", listener_id);
                                break;
                            }
                            _ = tokio::time::sleep(delay) => {}
                        }
                    }
                }
            }
        }
    }

    info!("TCP accept loop stopped for listener={}", listener_id);
}

/// Handle a single accepted connection off the accept loop: perform the TLS
/// handshake (bounded by `handshake_timeout` so a slow-loris client cannot pin
/// the task forever), insert the connection into the shared map in PENDING
/// state, then dispatch `handle-connection`.
///
/// On handshake failure or timeout we simply return: the connection was never
/// inserted into the map, so there is nothing to clean up. The map insert MUST
/// happen before `handle-connection` is dispatched so the actor can reference
/// `conn_id` in its callbacks.
#[allow(clippy::too_many_arguments)]
async fn handle_accepted_connection(
    conn_id: u64,
    tcp_stream: TcpStream,
    peer_addr: SocketAddr,
    listen_addr: Arc<str>,
    tls_ctx: Arc<Option<TlsContext>>,
    st: Arc<SharedTcpState>,
    actor_id: TheaterId,
    actor_handle: ActorHandle,
    handshake_timeout: std::time::Duration,
) {
    let unified_stream = if let Some(ctx) = tls_ctx
        .as_ref()
        .as_ref()
        .filter(|c| c.server_auto_handshake)
    {
        if let Some(ref acceptor) = ctx.server_acceptor {
            debug!("tcp accept: performing TLS handshake for conn={}", conn_id);
            match tokio::time::timeout(handshake_timeout, acceptor.accept(tcp_stream)).await {
                Ok(Ok(tls_stream)) => {
                    info!("tcp accept: TLS handshake complete for conn={}", conn_id);
                    UnifiedStream::ServerTls(tls_stream)
                }
                Ok(Err(e)) => {
                    error!("TLS handshake failed for conn={}: {}", conn_id, e);
                    return; // Drop the connection
                }
                Err(_) => {
                    warn!(
                        "TLS handshake timed out after {:?} for conn={} from {}; dropping",
                        handshake_timeout, conn_id, peer_addr
                    );
                    return; // Drop the connection
                }
            }
        } else {
            UnifiedStream::Plain(tcp_stream)
        }
    } else {
        UnifiedStream::Plain(tcp_stream)
    };

    st.connections.lock().await.insert(
        conn_id,
        ConnectionEntry {
            stream: Arc::new(Mutex::new(StreamState::Full(Box::new(unified_stream)))),
            peer_addr,
            origin: ConnOrigin::Accepted(listen_addr),
            owner: actor_id,
            state: ConnectionState::Pending,
            data_mode: DataMode::Passive,
            reader: None,
            peer_cert_sha256: None,
        },
    );

    let params = Value::Tuple(vec![Value::String(id_to_string(conn_id))]);
    if let Err(e) = actor_handle
        .call_function(
            "theater:simple/tcp-client.handle-connection".to_string(),
            params,
        )
        .await
    {
        error!(
            "Failed to call handle-connection for conn={}: {}",
            conn_id, e
        );
        st.connections.lock().await.remove(&conn_id);
    }
}

/// What `connect` and `connect-async` both need to make a connection.
#[derive(Clone)]
struct Connector {
    st: Arc<SharedTcpState>,
    actor_id: TheaterId,
    allowed_connect: Option<Vec<String>>,
    tls_ctx: Arc<Option<TlsContext>>,
    tls_error: Option<String>,
    deadline: Option<std::time::Duration>,
}

impl Connector {
    /// Everything that can refuse a connect before any socket is made.
    async fn check(&self, address: &str) -> Result<(), Value> {
        check_address(&self.allowed_connect, "connect", address)?;
        refuse_broken_tls(&self.tls_error, "connect")?;
        self.st.check_connection_limit().await
    }

    /// Connect to `address`, with the TLS handshake if configured. The entry is
    /// active, in passive data mode, and not yet in the shared map. Dropping
    /// the future closes its socket.
    async fn open(&self, address: &str) -> Result<ConnectionEntry, String> {
        let tcp_stream = connect_within(address, self.deadline).await?;
        let peer_addr = tcp_stream.peer_addr().map_err(|e| e.to_string())?;

        // Apply TLS if configured AND auto_handshake is enabled.
        // STARTTLS-style protocols set client_tls.auto_handshake = false:
        // the connector is built (so upgrade-to-tls-client works) but
        // connect() returns a plain TCP stream until the actor explicitly
        // upgrades it after negotiating the STARTTLS handshake.
        let tls = self
            .tls_ctx
            .as_ref()
            .as_ref()
            .filter(|c| c.client_auto_handshake)
            .and_then(|c| Some((c.client_connector.as_ref()?, c.client_handshake_timeout)));
        let (stream, peer_cert_sha256) = match tls {
            None => (UnifiedStream::Plain(tcp_stream), None),
            Some((connector, handshake_deadline)) => {
                // Extract hostname from address for SNI
                let server_name =
                    tls::parse_server_name(address.split(':').next().unwrap_or(address))
                        .map_err(|e| e.to_string())?;
                debug!(
                    "tcp connect: performing TLS handshake with SNI {:?}",
                    server_name
                );
                let tls_stream =
                    client_handshake_within(connector, server_name, tcp_stream, handshake_deadline)
                        .await
                        .map_err(|e| format!("TLS handshake failed: {}", e))?;
                info!("tcp connect: TLS handshake complete");
                let cert = peer_cert_sha256(&tls_stream);
                (UnifiedStream::ClientTls(tls_stream), cert)
            }
        };

        Ok(ConnectionEntry {
            stream: Arc::new(Mutex::new(StreamState::Full(Box::new(stream)))),
            peer_addr,
            origin: ConnOrigin::Connected(address.to_string()),
            owner: self.actor_id,
            state: ConnectionState::Active, // Outbound = active
            data_mode: DataMode::Passive,
            reader: None,
            peer_cert_sha256,
        })
    }
}

/// The part of `connect-async` that waits: connect, then tell the actor with
/// `on-connect`. `cancel` is the actor's own token: when the actor stops, a
/// connect still under way is dropped, which closes its socket, and nobody is
/// told.
async fn run_connect_async(
    connector: Connector,
    conn_id: u64,
    address: String,
    actor_handle: ActorHandle,
    cancel: CancellationToken,
) {
    let opened = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            debug!("tcp connect-async conn={} to {} dropped: the actor stopped", conn_id, address);
            return;
        }
        opened = connector.open(&address) => opened,
    };

    let st = &connector.st;
    let outcome = match opened {
        Ok(entry) => {
            let mut connections = st.connections.lock().await;
            // Asked under the lock: the actor's cleanup cancels first and then
            // takes this lock to remove what the actor owns, so either it finds
            // this entry or the entry is dropped here.
            if cancel.is_cancelled() {
                return;
            }
            connections.insert(conn_id, entry);
            debug!("tcp connected (async) to {} as conn={}", address, conn_id);
            Ok(Box::new(Value::Tuple(vec![])))
        }
        Err(e) => {
            debug!("tcp connect-async conn={} to {}: {}", conn_id, address, e);
            Err(Box::new(Value::String(e)))
        }
    };

    let connected = outcome.is_ok();
    let params = Value::Tuple(vec![
        Value::String(id_to_string(conn_id)),
        Value::Result {
            ok_type: ValueType::Tuple(vec![]),
            err_type: ValueType::String,
            value: outcome,
        },
    ]);
    if let Err(e) = actor_handle
        .call_function("theater:simple/tcp-client.on-connect".to_string(), params)
        .await
    {
        error!("Failed to call on-connect for conn={}: {}", conn_id, e);
        // Unless on-connect handed it to another actor before it failed.
        let still_ours = st
            .connections
            .lock()
            .await
            .get(&conn_id)
            .is_some_and(|c| c.owner == connector.actor_id);
        if connected && still_ours {
            close_and_remove_connection(st, conn_id).await;
        }
    }
}

/// Core logic for the `transfer-async` host function, factored out of the
/// closure so it can be unit-tested without a wasm guest.
///
/// Flips ownership of `conn` (Pending -> Active, owner = target) in the shared
/// map, then dispatches the target's `handle-connection-transfer` in a
/// DETACHED task and returns immediately — it does NOT await the target's full
/// request lifecycle the way `transfer` does. On Err/trap from the detached
/// call, the connection is closed and removed from the shared map so a failed
/// handoff can't leak a dangling entry.
async fn do_transfer_async(
    st: Arc<SharedTcpState>,
    actor_id: TheaterId,
    theater_tx: tokio::sync::mpsc::UnboundedSender<theater::messages::TheaterCommand>,
    input: &Value,
) -> Result<Value, Value> {
    let (conn_id_str, target_actor_str) = parse_two_strings(input)?;
    let conn_id = string_to_id(&conn_id_str)?;

    let target_actor: TheaterId = target_actor_str
        .parse()
        .map_err(|e| Value::String(format!("Invalid actor ID: {}", e)))?;

    // Resolve the target's handle up front so a bad target fails the caller
    // synchronously (before we flip ownership), rather than silently in the
    // detached task.
    let (handle_tx, handle_rx) = tokio::sync::oneshot::channel();
    let get_handle_cmd = theater::messages::TheaterCommand::GetActorHandle {
        actor_id: target_actor,
        response_tx: handle_tx,
    };
    theater_tx
        .send(get_handle_cmd)
        .map_err(|e| Value::String(format!("Failed to get target handle: {}", e)))?;

    let target_handle = match handle_rx.await {
        Ok(Some(handle)) => handle,
        Ok(None) => return Err(Value::String("Target actor handle not found".to_string())),
        Err(e) => return Err(Value::String(format!("Failed to receive handle: {}", e))),
    };

    // Flip ownership + activate under the outer lock.
    {
        let mut connections = st.connections.lock().await;
        let entry = connections
            .get_mut(&conn_id)
            .ok_or_else(|| Value::String(format!("Connection not found: {}", conn_id_str)))?;

        if entry.owner != actor_id {
            return Err(Value::String(format!(
                "Connection {} not owned by this actor",
                conn_id_str
            )));
        }
        st.check_receiver(target_actor, &entry.origin)?;

        let old_owner = entry.owner;
        entry.owner = target_actor;
        entry.state = ConnectionState::Active;

        info!(
            "tcp transferred (async) conn={} from {} to {} (now active)",
            conn_id, old_owner, target_actor
        );
    }

    // Dispatch handle-connection-transfer WITHOUT awaiting the handler's full
    // lifecycle. On Err/trap, close and remove the connection so a failed
    // handoff doesn't leak a dangling entry in the shared map (analogous to
    // the accept loop's handle-connection cleanup).
    let st_for_cleanup = st.clone();
    let conn_id_for_call = conn_id_str.clone();
    tokio::spawn(async move {
        let params = Value::String(conn_id_for_call);
        if let Err(e) = target_handle
            .call_function(
                "theater:simple/tcp-client.handle-connection-transfer".to_string(),
                params,
            )
            .await
        {
            error!(
                "handle-connection-transfer (async) failed for conn={}: {:?}; closing",
                conn_id, e
            );
            close_and_remove_connection(&st_for_cleanup, conn_id).await;
        }
    });

    Ok(Value::Tuple(vec![]))
}

impl TcpHandler {
    /// One actor's handler, made from this template: the connection state
    /// shared (for transfer), everything per actor (its timeouts included) new.
    fn new_instance(&self, config: Option<&HandlerConfig>) -> TcpHandler {
        let tcp_config = match config {
            Some(c) => c.parse::<TcpHandlerConfig>().unwrap_or_else(|e| {
                tracing::warn!("invalid tcp handler config: {}; using default", e);
                self.config.clone()
            }),
            None => self.config.clone(),
        };

        // A new config rebuilds the TLS context; none reuses the current one.
        let (tls_context, tls_error) = if config.is_some() {
            build_tls(&tcp_config)
        } else {
            (self.tls_context.clone(), self.tls_error.clone())
        };

        // Apply a per-actor manifest `idle_timeout_secs` onto the shared state.
        // The state itself is shared across all instances (the key for transfer,
        // below), and it was built by the template with no timeout — so without
        // this, a manifest-provided idle_timeout_secs would be silently ignored.
        // Only override when the manifest actually sets it, so an actor that
        // omits the field never clobbers a value a sibling actor configured.
        if let Some(secs) = tcp_config.idle_timeout_secs {
            self.shared_state
                .set_idle_timeout(Some(std::time::Duration::from_secs(secs)));
        }

        // Share the same state across all instances - this is the key for transfer!
        // Each instance gets its own cancellation token (cancelled when that actor shuts down)
        TcpHandler {
            config: tcp_config,
            shared_state: self.shared_state.clone(), // Same Arc!
            actor_id: Arc::new(std::sync::Mutex::new(None)),
            actor_handle: Arc::new(std::sync::Mutex::new(None)),
            cancellation_token: CancellationToken::new(),
            tls_context,
            tls_error,
            timeouts: Arc::new(InstanceTimeouts::default()), // this actor's own, never shared
        }
    }
}

// ── Handler implementation ────────────────────────────────────────────────

impl Handler for TcpHandler {
    fn create_instance(&self, config: Option<&HandlerConfig>) -> Box<dyn Handler> {
        Box::new(self.new_instance(config))
    }

    fn check_child_config(&self, config: &HandlerConfig) -> Result<(), String> {
        let child = config
            .parse::<TcpHandlerConfig>()
            .map_err(|e| format!("invalid config: {}", e))?;
        self.config.check_child(&child)
    }

    fn name(&self) -> &str {
        "tcp"
    }

    fn imports(&self) -> Option<Vec<String>> {
        Some(
            self.interfaces()
                .iter()
                .map(|i| i.name().to_string())
                .collect(),
        )
    }

    fn exports(&self) -> Option<Vec<String>> {
        Some(vec!["theater:simple/tcp-client".to_string()])
    }

    fn interface_hashes(&self) -> Vec<(String, TypeHash)> {
        self.interfaces()
            .iter()
            .map(|i| (i.name().to_string(), i.hash()))
            .collect()
    }

    fn interfaces(&self) -> Vec<theater::pack_bridge::InterfaceImpl> {
        vec![tcp_interface()]
    }

    fn setup(
        &mut self,
        actor_handle: ActorHandle,
        _actor_instance: SharedActorInstance,
        shutdown_receiver: ShutdownReceiver,
        _event_rx: theater::handler::HandlerEventReceiver,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> {
        info!("TCP handler setup (passive mode)");

        // Store the actor_handle for use by listen()
        {
            let mut handle_guard = self.actor_handle.lock().unwrap();
            *handle_guard = Some(actor_handle);
        }

        // Get cancellation token to cancel on shutdown
        let cancel_token = self.cancellation_token.clone();
        let shared_state = self.shared_state.clone();
        let actor_id_for_cleanup = self.actor_id.clone();

        // Wait for shutdown, then clean up all resources OWNED BY THIS ACTOR.
        // The connections + listeners maps are shared across every TcpHandler
        // instance in the runtime — one map, many actors. So the cleanup must
        // filter by owner; clearing the whole map would wipe in-flight
        // connections owned by other actors. For TLS connections it also
        // drives `AsyncWriteExt::shutdown` so close_notify reaches the wire
        // before TCP FIN (the same shape as the `close` host function).
        Box::pin(async move {
            info!("TCP handler setup waiting for shutdown signal");
            // BIND the signal — do NOT drop it yet. The shutdown ack fires when
            // this `ShutdownSignal` is dropped (ShutdownSignal::drop), and the
            // runtime's `signal_shutdown` AWAITS that ack. Holding it to the end
            // of this cleanup — past the accept-loop join below — makes the
            // runtime wait for the listener fd to be released before it treats
            // the handler as shut down. Dropping it at the `.await` (the old
            // behaviour) acked before cleanup ran, so the fd release raced the
            // next rebind → EADDRINUSE on stop-then-spawn.
            let _shutdown_signal = shutdown_receiver.wait_for_shutdown().await;
            info!("TCP handler received shutdown, cleaning up resources");

            // Cancel all spawned background tasks (listeners, active mode readers)
            cancel_token.cancel();
            info!("TCP handler cancellation token cancelled");

            let actor_id_val = *actor_id_for_cleanup.lock().unwrap();
            if let Some(id) = actor_id_val {
                shared_state.receivers.lock().unwrap().remove(&id);
            }

            // Join this actor's active-listen accept loops so their TcpListeners
            // are dropped (fds released) BEFORE we fall out of scope and ack
            // (via `_shutdown_signal` drop). `cancel_token.cancel()` above told
            // them to exit; the listener fd lives only in these tasks, so a
            // provable join here is what makes a subsequent rebind safe. Drain
            // the handles under the lock, then release the lock before awaiting
            // (the tasks touch other shared maps on their way out).
            let accept_handles: Vec<tokio::task::JoinHandle<()>> = {
                let mut accept_tasks = shared_state.accept_tasks.lock().await;
                let owned: Vec<u64> = accept_tasks
                    .iter()
                    .filter(|(_, (owner, _))| Some(*owner) == actor_id_val)
                    .map(|(id, _)| *id)
                    .collect();
                owned
                    .into_iter()
                    .filter_map(|id| accept_tasks.remove(&id).map(|(_, handle)| handle))
                    .collect()
            };
            let accept_count = accept_handles.len();
            for handle in accept_handles {
                let _ = handle.await; // ignore JoinError (task cancelled/panicked)
            }
            if accept_count > 0 {
                info!(
                    "TCP handler joined {} accept loop(s) for actor {:?} (listener fds released)",
                    accept_count, actor_id_val
                );
            }

            // Collect connection IDs owned by this actor; release the outer
            // lock before driving per-connection shutdowns (those acquire
            // the inner stream mutex and may await).
            let to_remove: Vec<u64> = {
                let connections = shared_state.connections.lock().await;
                connections
                    .iter()
                    .filter(|(_, entry)| Some(entry.owner) == actor_id_val)
                    .map(|(id, _)| *id)
                    .collect()
            };
            let conn_count = to_remove.len();
            for conn_id in to_remove {
                shutdown_write_half_and_remove(&shared_state, conn_id).await;
            }
            if conn_count > 0 {
                info!(
                    "TCP handler closed {} connections owned by actor {:?}",
                    conn_count, actor_id_val
                );
            }

            // Same owner-filter for listeners.
            {
                let mut listeners = shared_state.listeners.lock().await;
                let before = listeners.len();
                listeners.retain(|_, entry| Some(entry.owner) != actor_id_val);
                let removed = before - listeners.len();
                if removed > 0 {
                    info!(
                        "TCP handler closed {} listeners owned by actor {:?}",
                        removed, actor_id_val
                    );
                }
            }

            info!("TCP handler shutdown complete");
            Ok(())
        })
    }

    fn register_host_functions(
        &mut self,
        imports: &mut theater::pack_bridge::HostImports,
        ctx: &mut HandlerContext,
    ) -> anyhow::Result<()> {
        info!("Setting up TCP host functions (Pack)");

        if ctx.is_satisfied("theater:simple/tcp") {
            info!("theater:simple/tcp already satisfied, skipping");
            return Ok(());
        }

        // Get actor ID from context
        let actor_id = ctx
            .actor_id
            .ok_or_else(|| anyhow::anyhow!("actor_id not set in HandlerContext"))?;

        // Captured by the transfer / transfer-async host functions, which used
        // to reach the theater command channel via `ctx.data().theater_tx`.
        let theater_tx = ctx
            .theater_tx
            .clone()
            .ok_or_else(|| anyhow::anyhow!("theater_tx not set in HandlerContext"))?;

        // Store actor_id for this instance
        {
            let mut id_guard = self.actor_id.lock().unwrap();
            *id_guard = Some(actor_id);
        }
        self.shared_state.receivers.lock().unwrap().insert(
            actor_id,
            TcpReceiver {
                allowed_listen: self.config.allowed_listen.clone(),
                allowed_connect: self.config.allowed_connect.clone(),
            },
        );

        // Update max_connections if configured
        // Note: We can't easily update the shared state's max_connections here
        // since it's already created. For now, first handler wins.

        let state = self.shared_state.clone();
        let actor_id_for_closures = actor_id;

        // Clone handler fields for use in listen() callback
        let actor_handle_for_listen = self.actor_handle.clone();
        let cancel_token_for_listen = self.cancellation_token.clone();

        // Clone state and actor_id for each closure
        let connector = Connector {
            st: state.clone(),
            actor_id: actor_id_for_closures,
            allowed_connect: self.config.allowed_connect.clone(),
            tls_ctx: self.tls_context.clone(),
            tls_error: self.tls_error.clone(),
            deadline: deadline_secs(self.config.connect_timeout_secs, CONNECT_TIMEOUT),
        };
        let actor_handle_for_connect_async = self.actor_handle.clone();
        let cancel_token_for_connect_async = self.cancellation_token.clone();

        let st_listen = state.clone();
        let allowed_listen_list = self.config.allowed_listen.clone();
        let aid_listen = actor_id_for_closures;
        let tls_for_listen = self.tls_context.clone();
        let tls_error_listen = self.tls_error.clone();

        let st_accept = state.clone();
        let aid_accept = actor_id_for_closures;
        let tls_for_accept = self.tls_context.clone();

        let st_activate = state.clone();
        let aid_activate = actor_id_for_closures;

        let st_set_active = state.clone();
        let aid_set_active = actor_id_for_closures;
        let actor_handle_for_set_active = self.actor_handle.clone();
        let cancel_token_for_set_active = self.cancellation_token.clone();
        let tls_for_set_active = self.tls_context.clone();

        let st_transfer = state.clone();
        let aid_transfer = actor_id_for_closures;

        let st_transfer_async = state.clone();
        let aid_transfer_async = actor_id_for_closures;

        let st_peer = state.clone();
        let aid_peer = actor_id_for_closures;

        let st_istls = state.clone();
        let aid_istls = actor_id_for_closures;

        let st_send = state.clone();
        let aid_send = actor_id_for_closures;

        let st_receive = state.clone();
        let aid_receive = actor_id_for_closures;
        let cancel_token_for_receive = self.cancellation_token.clone();

        let to_receive = self.timeouts.clone();
        let to_send = self.timeouts.clone();
        let to_set_read = self.timeouts.clone();
        let to_set_write = self.timeouts.clone();

        let st_close = state.clone();
        let aid_close = actor_id_for_closures;
        let st_peer_cert = state.clone();
        let aid_peer_cert = actor_id_for_closures;

        let st_upgrade_server = state.clone();
        let aid_upgrade_server = actor_id_for_closures;
        let tls_for_upgrade_server = self.tls_context.clone();

        let st_upgrade_client = state.clone();
        let aid_upgrade_client = actor_id_for_closures;
        let tls_for_upgrade_client = self.tls_context.clone();

        let st_close_listener = state.clone();
        let aid_close_listener = actor_id_for_closures;

        // ----------------------------------------------------------------
        // connect(address: string) -> result<string, string>
        // Outbound connections are immediately active
        // ----------------------------------------------------------------
        let connector_for_connect = connector.clone();
        imports.define(
            "theater:simple/tcp",
            "connect",
            pact_result_host_fn(move |input: Value| {
                let connector = connector_for_connect.clone();
                async move {
                    let _ph = PhaseLog::new("tcp.connect");
                    let address = parse_string(&input)?;
                    connector.check(&address).await?;
                    debug!("tcp connect to {}", address);

                    let entry = connector.open(&address).await.map_err(Value::String)?;
                    let id = connector.st.next_id();
                    connector.st.connections.lock().await.insert(id, entry);
                    debug!("tcp connected to {} as conn={}", address, id);
                    Ok::<Value, Value>(Value::String(id_to_string(id)))
                }
            }),
        );
        // ----------------------------------------------------------------
        // connect-async(address: string) -> result<string, string>
        // Non-blocking sibling of `connect`: answers the id at once, connects
        // in a detached task, and calls on-connect with the outcome.
        // ----------------------------------------------------------------
        imports.define(
            "theater:simple/tcp",
            "connect-async",
            pact_result_host_fn(move |input: Value| {
                let connector = connector.clone();
                let actor_handle_arc = actor_handle_for_connect_async.clone();
                let cancel = cancel_token_for_connect_async.clone();
                async move {
                    let _ph = PhaseLog::new("tcp.connect_async");
                    let address = parse_string(&input)?;
                    connector.check(&address).await?;
                    let actor_handle =
                        actor_handle_arc.lock().unwrap().clone().ok_or_else(|| {
                            Value::String("Actor handle not available".to_string())
                        })?;

                    let id = connector.st.next_id();
                    debug!("tcp connect-async to {} as conn={}", address, id);
                    tokio::spawn(run_connect_async(
                        connector,
                        id,
                        address,
                        actor_handle,
                        cancel,
                    ));
                    Ok::<Value, Value>(Value::String(id_to_string(id)))
                }
            }),
        );
        // ----------------------------------------------------------------
        // listen(address: string) -> result<string, string>
        // Binds a listener and spawns a background accept loop
        // ----------------------------------------------------------------
        imports.define(
            "theater:simple/tcp",
            "listen",
            pact_result_host_fn(move |input: Value| {
                let st = st_listen.clone();
                let allowed_listen = allowed_listen_list.clone();
                let actor_id = aid_listen;
                let actor_handle_arc = actor_handle_for_listen.clone();
                let cancel_token = cancel_token_for_listen.clone();
                let tls_ctx = tls_for_listen.clone();
                let tls_error = tls_error_listen.clone();

                async move {
                    let _ph = PhaseLog::new("tcp.listen");
                    let address = parse_string(&input)?;
                    check_address(&allowed_listen, "listen", &address)?;
                    refuse_broken_tls(&tls_error, "listen")?;
                    debug!("tcp listen on {}", address);

                    let listener = TcpListener::bind(&address)
                        .await
                        .map_err(|e| Value::String(e.to_string()))?;

                    let listener_id = st.next_id();
                    let has_tls = match tls_ctx.as_ref() {
                        Some(ctx) => ctx.server_acceptor.is_some(),
                        None => false,
                    };
                    info!(
                        "tcp listening on {} as listener={} (tls={})",
                        address, listener_id, has_tls
                    );

                    // Take the actor_handle for use in the accept loop
                    let actor_handle = {
                        let guard = actor_handle_arc.lock().unwrap();
                        guard.clone()
                    };
                    let Some(actor_handle) = actor_handle else {
                        return Err(Value::String(
                            "Actor handle not available - setup() not called?".to_string(),
                        ));
                    };

                    // Clone state for the background task
                    let st_for_task = st.clone();
                    let actor_id_for_task = actor_id;
                    let tls_ctx_for_task = tls_ctx.clone();

                    // Spawn background accept loop with cancellation support.
                    // The loop body lives in run_accept_loop (a free fn) so it
                    // can be unit-tested directly.
                    let accept_handle = tokio::spawn(run_accept_loop(
                        listener,
                        listener_id,
                        Arc::from(address.as_str()),
                        cancel_token,
                        tls_ctx_for_task,
                        st_for_task,
                        actor_id_for_task,
                        actor_handle,
                        TLS_HANDSHAKE_TIMEOUT,
                    ));

                    // Track the accept loop (owner + handle) so this actor's
                    // shutdown cleanup can cancel + JOIN it, releasing the
                    // listener fd before the handler acks (prevents EADDRINUSE on
                    // a fast stop-then-rebind). The fd lives only in this task.
                    st.accept_tasks
                        .lock()
                        .await
                        .insert(listener_id, (actor_id, accept_handle));

                    Ok::<Value, Value>(Value::String(id_to_string(listener_id)))
                }
            }),
        );
        // ----------------------------------------------------------------
        // accept(listener-id: string) -> result<string, string>
        // Manual accept - returns connection in PENDING state
        // ----------------------------------------------------------------
        imports.define(
            "theater:simple/tcp",
            "accept",
            pact_result_host_fn(move |input: Value| {
                let st = st_accept.clone();
                let actor_id = aid_accept;
                let tls_ctx = tls_for_accept.clone();
                async move {
                    let _ph = PhaseLog::new("tcp.accept");
                    let listener_id_str = parse_string(&input)?;
                    let listener_id = string_to_id(&listener_id_str)?;
                    debug!("tcp accept on listener={}", listener_id);

                    // Check ownership
                    let mut listeners = st.listeners.lock().await;
                    let entry = listeners.get_mut(&listener_id).ok_or_else(|| {
                        Value::String(format!("Listener not found: {}", listener_id_str))
                    })?;

                    if entry.owner != actor_id {
                        return Err(Value::String(format!(
                            "Listener {} not owned by this actor",
                            listener_id_str
                        )));
                    }
                    let listen_addr = entry.address.clone();

                    let (tcp_stream, peer_addr) = entry
                        .listener
                        .accept()
                        .await
                        .map_err(|e| Value::String(e.to_string()))?;

                    let conn_id = st.next_id();
                    drop(listeners); // Release lock before acquiring connections lock

                    // Apply TLS if configured
                    let unified_stream = if let Some(ctx) = tls_ctx
                        .as_ref()
                        .as_ref()
                        .filter(|c| c.server_auto_handshake)
                    {
                        if let Some(ref acceptor) = ctx.server_acceptor {
                            debug!(
                                "tcp manual accept: performing TLS handshake for conn={}",
                                conn_id
                            );
                            let tls_stream = acceptor.accept(tcp_stream).await.map_err(|e| {
                                Value::String(format!("TLS handshake failed: {}", e))
                            })?;
                            info!(
                                "tcp manual accept: TLS handshake complete for conn={}",
                                conn_id
                            );
                            UnifiedStream::ServerTls(tls_stream)
                        } else {
                            UnifiedStream::Plain(tcp_stream)
                        }
                    } else {
                        UnifiedStream::Plain(tcp_stream)
                    };

                    st.connections.lock().await.insert(
                        conn_id,
                        ConnectionEntry {
                            stream: Arc::new(Mutex::new(StreamState::Full(Box::new(
                                unified_stream,
                            )))),
                            peer_addr,
                            origin: ConnOrigin::Accepted(listen_addr),
                            owner: actor_id,
                            state: ConnectionState::Pending, // Starts pending!
                            data_mode: DataMode::Passive,
                            reader: None,
                            peer_cert_sha256: None,
                        },
                    );
                    debug!("tcp accepted conn={} from {} (pending)", conn_id, peer_addr);
                    Ok::<Value, Value>(Value::String(id_to_string(conn_id)))
                }
            }),
        );
        // ----------------------------------------------------------------
        // activate(connection-id: string) -> result<_, string>
        // Activate a pending connection for this actor
        // ----------------------------------------------------------------
        imports.define(
            "theater:simple/tcp",
            "activate",
            pact_result_host_fn(move |input: Value| {
                let st = st_activate.clone();
                let actor_id = aid_activate;
                async move {
                    let _ph = PhaseLog::new("tcp.activate");
                    let conn_id_str = parse_string(&input)?;
                    let conn_id = string_to_id(&conn_id_str)?;

                    let mut connections = st.connections.lock().await;
                    let entry = connections.get_mut(&conn_id).ok_or_else(|| {
                        Value::String(format!("Connection not found: {}", conn_id_str))
                    })?;

                    if entry.owner != actor_id {
                        return Err(Value::String(format!(
                            "Connection {} not owned by this actor",
                            conn_id_str
                        )));
                    }

                    if entry.state == ConnectionState::Active {
                        return Err(Value::String(format!(
                            "Connection {} is already active",
                            conn_id_str
                        )));
                    }

                    entry.state = ConnectionState::Active;
                    debug!("tcp activated conn={}", conn_id);
                    Ok::<Value, Value>(Value::Tuple(vec![]))
                }
            }),
        );
        // ----------------------------------------------------------------
        // set-active(connection-id: string, mode: string) -> result<_, string>
        // Set data mode: "passive", "active", "once", or "active-tls".
        //
        // "active-tls" is "active" with a server TLS upgrade queued before the
        // read loop starts, so its first act is the handshake. Activating, then
        // calling upgrade-to-tls-server, races: the read loop can read the
        // client's ClientHello as plain bytes before the upgrade is queued (the
        // client speaks first, so it is often already buffered). An upgrade
        // requested from on-data is safe either way: the loop reads nothing
        // more until on-data returns.
        // ----------------------------------------------------------------
        imports.define(
            "theater:simple/tcp",
                "set-active",
                pact_result_host_fn(move |input: Value| {
                    let st = st_set_active.clone();
                    let actor_id = aid_set_active;
                    let actor_handle_arc = actor_handle_for_set_active.clone();
                    let cancel_token = cancel_token_for_set_active.clone();
                    let tls_ctx = tls_for_set_active.clone();
                    async move {
                        let _ph = PhaseLog::new("tcp.set_active");
                        let (conn_id_str, mode_str) = parse_two_strings(&input)?;
                        let conn_id = string_to_id(&conn_id_str)?;

                        let new_mode = match mode_str.as_str() {
                            "passive" => DataMode::Passive,
                            "active" | "active-tls" => DataMode::Active,
                            "once" => DataMode::Once,
                            _ => {
                                return Err(Value::String(format!(
                                    "Invalid mode '{}': expected 'passive', 'active', 'active-tls', or 'once'",
                                    mode_str
                                )));
                            }
                        };
                        // "active-tls": the server acceptor, checked before anything changes
                        let tls_first = if mode_str == "active-tls" {
                            match tls_ctx.as_ref().as_ref().and_then(|c| c.server_acceptor.clone()) {
                                Some(a) => Some(a),
                                None => {
                                    return Err(Value::String(
                                        "server_tls not configured on this handler".into(),
                                    ))
                                }
                            }
                        } else {
                            None
                        };

                        let mut connections = st.connections.lock().await;
                        let entry = connections.get_mut(&conn_id).ok_or_else(|| {
                            Value::String(format!("Connection not found: {}", conn_id_str))
                        })?;

                        if entry.owner != actor_id {
                            return Err(Value::String(format!(
                                "Connection {} not owned by this actor",
                                conn_id_str
                            )));
                        }

                        if entry.state != ConnectionState::Active {
                            return Err(Value::String(format!(
                                "Connection {} must be activated before setting data mode",
                                conn_id_str
                            )));
                        }

                        let old_mode = entry.data_mode;
                        if tls_first.is_some() && old_mode != DataMode::Passive {
                            return Err(Value::String(format!(
                                "Connection {} must be passive for active-tls",
                                conn_id_str
                            )));
                        }

                        // Handle mode transitions
                        match (old_mode, new_mode) {
                            (DataMode::Passive, DataMode::Active | DataMode::Once) => {
                                // Transitioning to active/once mode - split stream and spawn reader
                                let mut stream_guard = entry.stream.lock().await;
                                if tls_first.is_some() && stream_guard.is_tls() != Some(false) {
                                    return Err(Value::String(format!(
                                        "Connection {} is already TLS or closed",
                                        conn_id_str
                                    )));
                                }
                                let stream = std::mem::replace(&mut *stream_guard, StreamState::Closed);
                                let full_stream = match stream {
                                    StreamState::Full(s) => s,
                                    other @ StreamState::WriteOnly(_) => {
                                        // Restore — we replaced with Closed above.
                                        *stream_guard = other;
                                        return Err(Value::String(format!(
                                            "Connection {} is already in active mode",
                                            conn_id_str
                                        )));
                                    }
                                    StreamState::Closed => {
                                        return Err(Value::String(format!(
                                            "Connection {} is closed",
                                            conn_id_str
                                        )));
                                    }
                                };

                                let (read_half, write_half) = full_stream.into_split();
                                *stream_guard = StreamState::WriteOnly(write_half);
                                drop(stream_guard);
                                entry.data_mode = new_mode;
                                // its own token, so one connection's read loop can
                                // be ended without the actor's (0322)
                                let reader = cancel_token.child_token();
                                entry.reader = Some(reader.clone());

                                // Get actor handle for callbacks
                                let actor_handle = {
                                    let guard = actor_handle_arc.lock().unwrap();
                                    guard.clone()
                                };
                                let Some(actor_handle) = actor_handle else {
                                    return Err(Value::String(
                                        "Actor handle not available".to_string(),
                                    ));
                                };

                                // Spawn background read task with cancellation support
                                // (and, for active-tls, its upgrade queued first)
                                spawn_read_loop(
                                    conn_id,
                                    read_half,
                                    actor_handle,
                                    st.clone(),
                                    new_mode == DataMode::Once,
                                    reader,
                                    tls_first,
                                )
                                .await;

                                info!(
                                    "tcp conn={} set to {} mode, read loop spawned",
                                    conn_id, mode_str
                                );
                            }
                            (DataMode::Active | DataMode::Once, DataMode::Passive) => {
                                // Can't go back to passive once in active mode (stream is split)
                                return Err(Value::String(format!(
                                    "Cannot switch connection {} back to passive mode (stream is split)",
                                    conn_id_str
                                )));
                            }
                            (DataMode::Active, DataMode::Once) | (DataMode::Once, DataMode::Active) => {
                                // Can't switch between active and once (would need to stop/restart reader)
                                return Err(Value::String(format!(
                                    "Cannot switch connection {} between active and once modes",
                                    conn_id_str
                                )));
                            }
                            _ => {
                                // Same mode, no-op
                                debug!("tcp conn={} already in {} mode", conn_id, mode_str);
                            }
                        }

                        Ok::<Value, Value>(Value::Tuple(vec![]))
                    }
                }),
            );
        // ----------------------------------------------------------------
        // transfer(connection-id: string, target-actor: string) -> result<_, string>
        // Transfer connection to another actor (and activate it)
        // ----------------------------------------------------------------
        let theater_tx_for_transfer = theater_tx.clone();
        imports.define(
            "theater:simple/tcp",
            "transfer",
            pact_result_host_fn(move |input: Value| {
                let st = st_transfer.clone();
                let actor_id = aid_transfer;
                let theater_tx = theater_tx_for_transfer.clone();
                async move {
                    let _ph = PhaseLog::new("tcp.transfer");
                    let (conn_id_str, target_actor_str) = parse_two_strings(&input)?;
                    let conn_id = string_to_id(&conn_id_str)?;

                    let target_actor: TheaterId = target_actor_str
                        .parse()
                        .map_err(|e| Value::String(format!("Invalid actor ID: {}", e)))?;

                    {
                        let mut connections = st.connections.lock().await;
                        let entry = connections.get_mut(&conn_id).ok_or_else(|| {
                            Value::String(format!("Connection not found: {}", conn_id_str))
                        })?;

                        if entry.owner != actor_id {
                            return Err(Value::String(format!(
                                "Connection {} not owned by this actor",
                                conn_id_str
                            )));
                        }
                        st.check_receiver(target_actor, &entry.origin)?;

                        // Transfer ownership and activate
                        let old_owner = entry.owner;
                        entry.owner = target_actor;
                        entry.state = ConnectionState::Active;

                        info!(
                            "tcp transferred conn={} from {} to {} (now active)",
                            conn_id, old_owner, target_actor
                        );
                    }

                    // Get target actor's handle and call handle-connection-transfer
                    let (handle_tx, handle_rx) = tokio::sync::oneshot::channel();
                    let get_handle_cmd = theater::messages::TheaterCommand::GetActorHandle {
                        actor_id: target_actor,
                        response_tx: handle_tx,
                    };
                    theater_tx.send(get_handle_cmd).map_err(|e| {
                        Value::String(format!("Failed to get target handle: {}", e))
                    })?;

                    let target_handle = match handle_rx.await {
                        Ok(Some(handle)) => handle,
                        Ok(None) => {
                            return Err(Value::String("Target actor handle not found".to_string()))
                        }
                        Err(e) => {
                            return Err(Value::String(format!("Failed to receive handle: {}", e)))
                        }
                    };

                    // Call handle-connection-transfer on target
                    // Just pass conn_id - runtime will prepend state to make (state, conn_id)
                    let params = Value::String(conn_id_str.clone());
                    if let Err(e) = target_handle
                        .call_function(
                            "theater:simple/tcp-client.handle-connection-transfer".to_string(),
                            params,
                        )
                        .await
                    {
                        warn!("Failed to call handle-connection-transfer: {:?}", e);
                        // Don't fail the transfer, just log the warning
                    }

                    Ok::<Value, Value>(Value::Tuple(vec![]))
                }
            }),
        );
        // ----------------------------------------------------------------
        // transfer-async(connection-id: string, target-actor: string) -> result<_, string>
        //
        // Non-blocking sibling of `transfer`. Flips ownership (Pending ->
        // Active, owner = target) in the shared map, then dispatches the
        // target's handle-connection-transfer in a DETACHED task and
        // returns immediately — it does NOT await the target's full
        // request lifecycle the way `transfer` does. This lets a single
        // acceptor hand off many connections without serializing on each
        // target's handler completing (see changes/proposals/warm-actor-pool.md,
        // Gap B). If the detached call returns Err or the target traps, the
        // connection is closed and removed from the shared map.
        // ----------------------------------------------------------------
        imports.define(
            "theater:simple/tcp",
            "transfer-async",
            pact_result_host_fn(move |input: Value| {
                let st = st_transfer_async.clone();
                let actor_id = aid_transfer_async;
                let theater_tx = theater_tx.clone();
                async move {
                    let _ph = PhaseLog::new("tcp.transfer_async");
                    do_transfer_async(st, actor_id, theater_tx, &input).await
                }
            }),
        );
        // ----------------------------------------------------------------
        // peer-address(connection-id: string) -> result<string, string>
        // Get peer address (works in pending or active state)
        // ----------------------------------------------------------------
        imports.define(
            "theater:simple/tcp",
            "peer-address",
            pact_result_host_fn(move |input: Value| {
                let st = st_peer.clone();
                let actor_id = aid_peer;
                async move {
                    let _ph = PhaseLog::new("tcp.peer_address");
                    let conn_id_str = parse_string(&input)?;
                    let conn_id = string_to_id(&conn_id_str)?;

                    let connections = st.connections.lock().await;
                    let entry = connections.get(&conn_id).ok_or_else(|| {
                        Value::String(format!("Connection not found: {}", conn_id_str))
                    })?;

                    if entry.owner != actor_id {
                        return Err(Value::String(format!(
                            "Connection {} not owned by this actor",
                            conn_id_str
                        )));
                    }

                    Ok::<Value, Value>(Value::String(entry.peer_addr.to_string()))
                }
            }),
        );
        // ----------------------------------------------------------------
        // is-tls(connection-id: string) -> result<bool, string>
        // Positively report whether a connection is encrypted. Reads the live
        // stream variant (ground truth), so a STARTTLS-style actor can HARD-
        // require encryption before sending sensitive bytes instead of
        // inferring it from an upgrade-to-tls-server result. Works in pending
        // or active state; Err only if the connection is unknown, not owned,
        // or already closed.
        // ----------------------------------------------------------------
        imports.define(
            "theater:simple/tcp",
            "is-tls",
            pact_result_host_fn(move |input: Value| {
                let st = st_istls.clone();
                let actor_id = aid_istls;
                async move {
                    let _ph = PhaseLog::new("tcp.is_tls");
                    let conn_id_str = parse_string(&input)?;
                    let conn_id = string_to_id(&conn_id_str)?;

                    // Lock the outer map only long enough to validate metadata
                    // and clone the per-connection stream Arc — then read the
                    // stream variant without holding the outer lock (same lock
                    // ordering as send/receive).
                    let stream_arc = {
                        let connections = st.connections.lock().await;
                        let entry = connections.get(&conn_id).ok_or_else(|| {
                            Value::String(format!("Connection not found: {}", conn_id_str))
                        })?;

                        if entry.owner != actor_id {
                            return Err(Value::String(format!(
                                "Connection {} not owned by this actor",
                                conn_id_str
                            )));
                        }

                        entry.stream.clone()
                    };

                    let is_tls = stream_arc.lock().await.is_tls().ok_or_else(|| {
                        Value::String(format!("Connection {} is closed", conn_id_str))
                    })?;

                    Ok::<Value, Value>(Value::Bool(is_tls))
                }
            }),
        );
        // ----------------------------------------------------------------
        // send(connection-id: string, data: list<u8>) -> result<u64, string>
        // ----------------------------------------------------------------
        imports.define(
            "theater:simple/tcp",
            "send",
            pact_result_host_fn(move |input: Value| {
                let st = st_send.clone();
                let to_send = to_send.clone();
                let actor_id = aid_send;
                async move {
                    let _ph = PhaseLog::new("tcp.send");
                    let (conn_id_str, data) = parse_string_and_bytes(&input)?;
                    let conn_id = string_to_id(&conn_id_str)?;
                    let len = data.len();

                    // Lock the outer map only long enough to validate metadata
                    // and clone the per-connection stream Arc. The actual I/O
                    // runs without holding the outer lock — that lets two
                    // actors do I/O on different connections in parallel.
                    let stream_arc = {
                        let connections = st.connections.lock().await;
                        let entry = connections.get(&conn_id).ok_or_else(|| {
                            Value::String(format!("Connection not found: {}", conn_id_str))
                        })?;

                        if entry.owner != actor_id {
                            return Err(Value::String(format!(
                                "Connection {} not owned by this actor",
                                conn_id_str
                            )));
                        }

                        if entry.state == ConnectionState::Pending {
                            return Err(Value::String(format!(
                                "Connection {} is pending - call activate() or transfer() first",
                                conn_id_str
                            )));
                        }

                        entry.stream.clone()
                    };

                    // write_all and flush (a TLS stream may keep the tail buffered until
                    // flushed, #264), together bounded by this actor's write timeout
                    let bound = to_send.write();
                    send_bounded(&st, conn_id, &stream_arc, &data, bound).await?;

                    debug!("tcp send conn={} {} bytes", conn_id, len);
                    Ok::<Value, Value>(Value::U64(len as u64))
                }
            }),
        );
        // ----------------------------------------------------------------
        // receive(connection-id: string, max-bytes: u32) -> result<list<u8>, string>
        // ----------------------------------------------------------------
        imports.define(
            "theater:simple/tcp",
                "receive",
                pact_result_host_fn(move |input: Value| {
                    let st = st_receive.clone();
                    let actor_id = aid_receive;
                    let cancel_token = cancel_token_for_receive.clone();
                    let to_receive = to_receive.clone();
                    async move {
                        let _ph = PhaseLog::new("tcp.receive");
                        let (conn_id_str, max_bytes) = parse_string_and_u32(&input)?;
                        let conn_id = string_to_id(&conn_id_str)?;

                        // Lock the outer map only long enough to validate metadata
                        // and clone the per-connection stream Arc. The actual read
                        // runs without holding the outer lock so other actors can
                        // do their own I/O concurrently on other connections.
                        let stream_arc = {
                            let connections = st.connections.lock().await;
                            let entry = connections.get(&conn_id).ok_or_else(|| {
                                Value::String(format!("Connection not found: {}", conn_id_str))
                            })?;

                            if entry.owner != actor_id {
                                return Err(Value::String(format!(
                                    "Connection {} not owned by this actor",
                                    conn_id_str
                                )));
                            }

                            if entry.state == ConnectionState::Pending {
                                return Err(Value::String(format!(
                                    "Connection {} is pending - call activate() or transfer() first",
                                    conn_id_str
                                )));
                            }

                            if entry.data_mode != DataMode::Passive {
                                return Err(Value::String(format!(
                                    "Connection {} is in active mode - data is pushed via on-data callback",
                                    conn_id_str
                                )));
                            }

                            entry.stream.clone()
                        };

                        let mut stream_guard = stream_arc.lock().await;
                        let stream = match &mut *stream_guard {
                            StreamState::Full(stream) => stream,
                            StreamState::WriteOnly(_) => {
                                return Err(Value::String(format!(
                                    "Connection {} read half not available (in active mode)",
                                    conn_id_str
                                )));
                            }
                            StreamState::Closed => {
                                return Err(Value::String(format!(
                                    "Connection {} is closed",
                                    conn_id_str
                                )));
                            }
                        };

                        let mut buf = vec![0u8; max_bytes as usize];

                        // Interruptible on shutdown and (optionally) bounded by
                        // the actor's read timeout. See `read_once_bounded`.
                        let read_timeout = to_receive.read();
                        let n = read_once_bounded(
                            stream,
                            &mut buf,
                            read_timeout,
                            &cancel_token,
                            conn_id,
                        )
                        .await?;

                        debug!(
                            "tcp receive conn={} {} bytes (max={})",
                            conn_id, n, max_bytes
                        );
                        buf.truncate(n);
                        Ok::<Value, Value>(Value::List {
                            elem_type: ValueType::U8,
                            items: buf.into_iter().map(Value::U8).collect(),
                        })
                    }
                }),
            );
        // ----------------------------------------------------------------
        // set-read-timeout(timeout-ms: u64) -> result<_, string>
        //
        // Bound how long a passive receive() may block. 0 disables (the
        // historic block-forever default). Opt-in, actor-wide — stored on this
        // actor's own InstanceTimeouts, never another's; a receive() with no
        // data within the bound returns Err("timeout: ..."). Makes a sequential
        // actor resilient to a stalled peer instead of permanently wedged.
        // ----------------------------------------------------------------
        imports.define(
            "theater:simple/tcp",
            "set-read-timeout",
            pact_result_host_fn(move |input: Value| {
                let to = to_set_read.clone();
                async move {
                    let _ph = PhaseLog::new("tcp.set-read-timeout");
                    let ms = parse_u64(&input)?;
                    to.set_read(match ms {
                        0 => None,
                        ms => Some(std::time::Duration::from_millis(ms)),
                    });
                    debug!("tcp set-read-timeout = {}ms (0=disabled)", ms);
                    Ok::<Value, Value>(Value::Tuple(vec![]))
                }
            }),
        );
        // ----------------------------------------------------------------
        // set-write-timeout(timeout-ms: u64) -> result<_, string>
        //
        // Bound how long one send() may take. 0 disables (the default).
        // Actor-wide, this actor only. A send() not written and flushed in
        // full within the bound returns Err("timeout: ...") and the connection
        // is dropped, instead of holding the actor while the peer doesn't read.
        // It bounds the whole send, not a gap between bytes.
        // ----------------------------------------------------------------
        imports.define(
            "theater:simple/tcp",
            "set-write-timeout",
            pact_result_host_fn(move |input: Value| {
                let to = to_set_write.clone();
                async move {
                    let _ph = PhaseLog::new("tcp.set-write-timeout");
                    let ms = parse_u64(&input)?;
                    to.set_write(match ms {
                        0 => None,
                        ms => Some(std::time::Duration::from_millis(ms)),
                    });
                    debug!("tcp set-write-timeout = {}ms (0=disabled)", ms);
                    Ok::<Value, Value>(Value::Tuple(vec![]))
                }
            }),
        );
        // ----------------------------------------------------------------
        // close(connection-id: string) -> result<_, string>
        //
        // Gracefully shuts the write side of the stream before dropping —
        // for TLS streams this sends the close_notify alert so strict
        // clients (e.g. rustls) don't see an "unexpected EOF". Plain TCP
        // streams get a normal FIN.
        // ----------------------------------------------------------------
        imports.define(
            "theater:simple/tcp",
                "close",
                pact_result_host_fn(move |input: Value| {
                    let st = st_close.clone();
                    let actor_id = aid_close;
                    async move {
                        let _ph = PhaseLog::new("tcp.close");
                        let conn_id_str = parse_string(&input)?;
                        let conn_id = string_to_id(&conn_id_str)?;

                        // Take the stream out of the map first, holding the
                        // outer lock only long enough to validate ownership
                        // and remove the entry.
                        let stream_arc = {
                            let mut connections = st.connections.lock().await;
                            let entry = connections.get(&conn_id).ok_or_else(|| {
                                Value::String(format!("Connection not found: {}", conn_id_str))
                            })?;
                            if entry.owner != actor_id {
                                return Err(Value::String(format!(
                                    "Connection {} not owned by this actor",
                                    conn_id_str
                                )));
                            }
                            let arc = entry.stream.clone();
                            connections.remove(&conn_id);
                            arc
                        };

                        // Move the stream out and call shutdown on the write
                        // side. Errors are non-fatal — peer may already have
                        // closed — but we log them at WARN so production can
                        // tell apart a clean close_notify-sent path from a
                        // shutdown failure that drops bytes (ticket #10).
                        let mut guard = stream_arc.lock().await;
                        let taken = std::mem::replace(&mut *guard, StreamState::Closed);
                        drop(guard);
                        let shutdown_result = match taken {
                            StreamState::Full(mut s) => {
                                Some(AsyncWriteExt::shutdown(&mut *s).await)
                            }
                            StreamState::WriteOnly(mut w) => {
                                Some(AsyncWriteExt::shutdown(&mut w).await)
                            }
                            StreamState::Closed => None,
                        };
                        match shutdown_result {
                            Some(Ok(())) => {
                                debug!("tcp close conn={} (graceful shutdown ok)", conn_id);
                            }
                            Some(Err(e)) => {
                                warn!(
                                    "tcp close conn={} shutdown error (close_notify may not have been sent): {}",
                                    conn_id, e
                                );
                            }
                            None => {
                                debug!("tcp close conn={} (already closed)", conn_id);
                            }
                        }
                        Ok::<Value, Value>(Value::Tuple(vec![]))
                    }
                }),
            );
        // ----------------------------------------------------------------
        // peer-cert-sha256(connection-id: string) -> result<string, string>
        //
        // The sha256 (hex) of the server's leaf certificate on a connection
        // this actor made with a client TLS handshake (connect with client_tls,
        // or upgrade-to-tls-client). With a CA-verified client the actor
        // learns it here, to sign over, as a pinned one knows it beforehand
        // (0325).
        // ----------------------------------------------------------------
        imports.define(
            "theater:simple/tcp",
            "peer-cert-sha256",
            pact_result_host_fn(move |input: Value| {
                let st = st_peer_cert.clone();
                let actor_id = aid_peer_cert;
                async move {
                    let conn_id_str = parse_string(&input)?;
                    let conn_id = string_to_id(&conn_id_str)?;
                    let connections = st.connections.lock().await;
                    let entry = connections.get(&conn_id).ok_or_else(|| {
                        Value::String(format!("Connection not found: {}", conn_id_str))
                    })?;
                    if entry.owner != actor_id {
                        return Err(Value::String(format!(
                            "Connection {} not owned by this actor",
                            conn_id_str
                        )));
                    }
                    entry
                        .peer_cert_sha256
                        .clone()
                        .map(Value::String)
                        .ok_or_else(|| {
                            Value::String(format!(
                                "Connection {} has no client TLS session (no peer certificate)",
                                conn_id_str
                            ))
                        })
                }
            }),
        );
        // ----------------------------------------------------------------
        // upgrade-to-tls-server(connection-id: string) -> result<_, string>
        //
        // For STARTTLS-style protocols: the actor accepts a plain TCP
        // connection, exchanges a few protocol lines, then calls this to
        // wrap the existing stream with TLS using the server_tls cert
        // configured on this handler. After this returns Ok, the same
        // connection-id transports TLS-encrypted bytes.
        // ----------------------------------------------------------------
        imports.define(
            "theater:simple/tcp",
            "upgrade-to-tls-server",
            pact_result_host_fn(move |input: Value| {
                let st = st_upgrade_server.clone();
                let actor_id = aid_upgrade_server;
                let tls_ctx = tls_for_upgrade_server.clone();
                async move {
                    let _ph = PhaseLog::new("tcp.upgrade_to_tls_server");
                    let conn_id_str = parse_string(&input)?;
                    let conn_id = string_to_id(&conn_id_str)?;

                    let acceptor = match tls_ctx.as_ref() {
                        Some(ctx) => match &ctx.server_acceptor {
                            Some(a) => a.clone(),
                            None => {
                                return Err(Value::String(
                                    "server_tls not configured on this handler".into(),
                                ))
                            }
                        },
                        None => {
                            return Err(Value::String(
                                "server_tls not configured on this handler".into(),
                            ))
                        }
                    };

                    let stream_arc = {
                        let connections = st.connections.lock().await;
                        let entry = connections.get(&conn_id).ok_or_else(|| {
                            Value::String(format!("Connection not found: {}", conn_id_str))
                        })?;
                        if entry.owner != actor_id {
                            return Err(Value::String(format!(
                                "Connection {} not owned by this actor",
                                conn_id_str
                            )));
                        }
                        if entry.state != ConnectionState::Active {
                            return Err(Value::String(format!(
                                "Connection {} must be activated before TLS upgrade",
                                conn_id_str
                            )));
                        }
                        if entry.data_mode == DataMode::Once {
                            return Err(Value::String(format!(
                                "Connection {} must be in passive or active mode for TLS upgrade",
                                conn_id_str
                            )));
                        }
                        if entry.data_mode == DataMode::Active {
                            if entry.stream.lock().await.is_tls() != Some(false) {
                                return Err(Value::String(format!(
                                    "Connection {} is already TLS or closed",
                                    conn_id_str
                                )));
                            }
                            drop(connections);
                            st.tls_upgrades.lock().await.insert(conn_id, acceptor);
                            st.tls_upgrades_changed
                                .send_modify(|n| *n = n.wrapping_add(1));
                            debug!("tcp upgrade-to-tls-server queued conn={}", conn_id);
                            return Ok::<Value, Value>(Value::Tuple(vec![]));
                        }
                        entry.stream.clone()
                    };

                    let mut guard = stream_arc.lock().await;
                    let taken = std::mem::replace(&mut *guard, StreamState::Closed);
                    let inner = match taken {
                        StreamState::Full(boxed) => *boxed,
                        StreamState::WriteOnly(w) => {
                            *guard = StreamState::WriteOnly(w);
                            return Err(Value::String(format!(
                                "Connection {} is split; TLS upgrade not supported",
                                conn_id_str
                            )));
                        }
                        StreamState::Closed => {
                            return Err(Value::String(format!(
                                "Connection {} is closed",
                                conn_id_str
                            )));
                        }
                    };
                    let tcp = match inner {
                        UnifiedStream::Plain(tcp) => tcp,
                        other => {
                            *guard = StreamState::Full(Box::new(other));
                            return Err(Value::String(format!(
                                "Connection {} is already TLS",
                                conn_id_str
                            )));
                        }
                    };

                    let tls_stream = match acceptor.accept(tcp).await {
                        Ok(s) => s,
                        Err(e) => {
                            // Stream is gone — leave entry as Closed.
                            return Err(Value::String(format!(
                                "TLS server handshake failed: {}",
                                e
                            )));
                        }
                    };
                    *guard = StreamState::Full(Box::new(UnifiedStream::ServerTls(tls_stream)));
                    drop(guard);

                    debug!("tcp upgrade-to-tls-server conn={}", conn_id);
                    Ok::<Value, Value>(Value::Tuple(vec![]))
                }
            }),
        );
        // ----------------------------------------------------------------
        // upgrade-to-tls-client(connection-id, server-name) -> result<_, string>
        //
        // The client-side mirror of upgrade-to-tls-server: wraps an
        // existing plain TCP connection with TLS using the client_tls
        // config. server-name is used for SNI and cert verification.
        // ----------------------------------------------------------------
        imports.define(
            "theater:simple/tcp",
            "upgrade-to-tls-client",
            pact_result_host_fn(move |input: Value| {
                let st = st_upgrade_client.clone();
                let actor_id = aid_upgrade_client;
                let tls_ctx = tls_for_upgrade_client.clone();
                async move {
                    let _ph = PhaseLog::new("tcp.upgrade_to_tls_client");
                    let (conn_id_str, server_name_str) = parse_two_strings(&input)?;
                    let conn_id = string_to_id(&conn_id_str)?;

                    let (connector, handshake_deadline) = match tls_ctx.as_ref() {
                        Some(ctx) => match &ctx.client_connector {
                            Some(c) => (c.clone(), ctx.client_handshake_timeout),
                            None => {
                                return Err(Value::String(
                                    "client_tls not configured on this handler".into(),
                                ))
                            }
                        },
                        None => {
                            return Err(Value::String(
                                "client_tls not configured on this handler".into(),
                            ))
                        }
                    };

                    let server_name = rustls::pki_types::ServerName::try_from(
                        server_name_str.clone(),
                    )
                    .map_err(|e| {
                        Value::String(format!("Invalid server name {:?}: {}", server_name_str, e))
                    })?;

                    let stream_arc = {
                        let connections = st.connections.lock().await;
                        let entry = connections.get(&conn_id).ok_or_else(|| {
                            Value::String(format!("Connection not found: {}", conn_id_str))
                        })?;
                        if entry.owner != actor_id {
                            return Err(Value::String(format!(
                                "Connection {} not owned by this actor",
                                conn_id_str
                            )));
                        }
                        if entry.state != ConnectionState::Active {
                            return Err(Value::String(format!(
                                "Connection {} must be activated before TLS upgrade",
                                conn_id_str
                            )));
                        }
                        if entry.data_mode != DataMode::Passive {
                            return Err(Value::String(format!(
                                "Connection {} must be in passive mode for TLS upgrade",
                                conn_id_str
                            )));
                        }
                        entry.stream.clone()
                    };

                    let mut guard = stream_arc.lock().await;
                    let taken = std::mem::replace(&mut *guard, StreamState::Closed);
                    let inner = match taken {
                        StreamState::Full(boxed) => *boxed,
                        StreamState::WriteOnly(w) => {
                            *guard = StreamState::WriteOnly(w);
                            return Err(Value::String(format!(
                                "Connection {} is split; TLS upgrade not supported",
                                conn_id_str
                            )));
                        }
                        StreamState::Closed => {
                            return Err(Value::String(format!(
                                "Connection {} is closed",
                                conn_id_str
                            )));
                        }
                    };
                    let tcp = match inner {
                        UnifiedStream::Plain(tcp) => tcp,
                        other => {
                            *guard = StreamState::Full(Box::new(other));
                            return Err(Value::String(format!(
                                "Connection {} is already TLS",
                                conn_id_str
                            )));
                        }
                    };

                    // The connection's lock is held throughout, so the deadline
                    // also bounds how long its other callers wait. On a miss
                    // the stream is dropped and the connection stays Closed.
                    let tls_stream = match client_handshake_within(
                        &connector,
                        server_name,
                        tcp,
                        handshake_deadline,
                    )
                    .await
                    {
                        Ok(s) => s,
                        Err(e) => {
                            return Err(Value::String(format!(
                                "TLS client handshake failed: {}",
                                e
                            )));
                        }
                    };
                    let peer_cert = peer_cert_sha256(&tls_stream);
                    *guard = StreamState::Full(Box::new(UnifiedStream::ClientTls(tls_stream)));
                    drop(guard);
                    // the stream lock is released before the map's, as everywhere else
                    if let Some(entry) = st.connections.lock().await.get_mut(&conn_id) {
                        entry.peer_cert_sha256 = peer_cert;
                    }

                    debug!(
                        "tcp upgrade-to-tls-client conn={} server_name={}",
                        conn_id, server_name_str
                    );
                    Ok::<Value, Value>(Value::Tuple(vec![]))
                }
            }),
        );
        // ----------------------------------------------------------------
        // close-listener(listener-id: string) -> result<_, string>
        // ----------------------------------------------------------------
        imports.define(
            "theater:simple/tcp",
            "close-listener",
            pact_result_host_fn(move |input: Value| {
                let st = st_close_listener.clone();
                let actor_id = aid_close_listener;
                async move {
                    let _ph = PhaseLog::new("tcp.close_listener");
                    let listener_id_str = parse_string(&input)?;
                    let listener_id = string_to_id(&listener_id_str)?;

                    close_listener(&st, actor_id, listener_id).await?;
                    debug!("tcp close listener={}", listener_id);
                    Ok::<Value, Value>(Value::Tuple(vec![]))
                }
            }),
        );

        ctx.mark_satisfied("theater:simple/tcp");
        info!("TCP host functions (Pack) set up successfully");
        Ok(())
    }

    fn supports_composite(&self) -> bool {
        true
    }
}

// ============================================================================
// Active Mode Read Loop
// ============================================================================

/// Buffer size for active mode reads
const ACTIVE_READ_BUFFER_SIZE: usize = 8192;

/// Remove the connection entry from the shared map and, for TLS streams in
/// the `WriteOnly(write_half)` state, flush the close_notify alert before the
/// underlying TCP gets FIN'd.
///
/// Used by `tcp_read_loop` on every cleanup branch (peer-EOF, read error,
/// cancellation). Without the shutdown call, dropping the WriteOnly write
/// half drops the rustls session without flushing its outgoing close_notify
/// alert — peers then observe a bare TCP FIN and surface it as
/// `UnexpectedEof` ("peer closed connection without sending TLS
/// close_notify"). The explicit `close` host function had this right
/// already (PR #45); this is the parallel fix for the auto-cleanup path.
async fn shutdown_write_half_and_remove(shared_state: &Arc<SharedTcpState>, conn_id: u64) {
    shared_state.tls_upgrades.lock().await.remove(&conn_id);
    let stream_arc = {
        let mut connections = shared_state.connections.lock().await;
        connections.remove(&conn_id).map(|e| e.stream)
    };
    let Some(stream_arc) = stream_arc else {
        return;
    };
    let mut guard = stream_arc.lock().await;
    let taken = std::mem::replace(&mut *guard, StreamState::Closed);
    drop(guard);
    match taken {
        StreamState::WriteOnly(mut w) => {
            if let Err(e) = AsyncWriteExt::shutdown(&mut w).await {
                warn!(
                    "tcp conn={} cleanup shutdown error (close_notify may not have been sent): {}",
                    conn_id, e
                );
            }
        }
        StreamState::Full(mut s) => {
            // Active-mode normally leaves the entry in WriteOnly state, but
            // handle Full defensively in case the reader exits before set-active
            // could complete the split.
            if let Err(e) = AsyncWriteExt::shutdown(&mut *s).await {
                warn!(
                    "tcp conn={} cleanup shutdown error (close_notify may not have been sent): {}",
                    conn_id, e
                );
            }
        }
        StreamState::Closed => {}
    }
}

/// Background task that reads from a connection and calls on-data/on-close callbacks.
///
/// This is spawned when a connection enters "active" or "once" mode.
/// Turn an active-mode plain connection into TLS: rejoin its halves, handshake
/// within `limit`, split it again. The write half goes back into `stream`; the
/// new read half is returned. Sends during the handshake fail as closed.
/// On `Err` the stream is left `Closed`.
async fn upgrade_active_to_tls(
    stream: &Arc<Mutex<StreamState>>,
    read_half: UnifiedReadHalf,
    acceptor: tokio_rustls::TlsAcceptor,
    limit: std::time::Duration,
) -> Result<UnifiedReadHalf, String> {
    let taken = std::mem::replace(&mut *stream.lock().await, StreamState::Closed);
    let tcp = match (read_half, taken) {
        (UnifiedReadHalf::Plain(r), StreamState::WriteOnly(UnifiedWriteHalf::Plain(w))) => {
            r.reunite(w).map_err(|e| format!("tls: {}", e))?
        }
        _ => return Err("tls: connection is not plain and active".to_string()),
    };
    let tls = match tokio::time::timeout(limit, acceptor.accept(tcp)).await {
        Err(_elapsed) => return Err("tls: handshake timed out".to_string()),
        Ok(Err(e)) => return Err(format!("tls: handshake failed: {}", e)),
        Ok(Ok(tls)) => tls,
    };
    let (read, write) = UnifiedStream::ServerTls(tls).into_split();
    *stream.lock().await = StreamState::WriteOnly(write);
    Ok(read)
}

/// Start a connection's read loop (active or once mode). With `tls_first`, a
/// server TLS upgrade is queued before the loop is spawned, so the loop's first
/// act is the handshake and no byte is read as plain text: set-active's
/// "active-tls". Queuing it after the loop has started (upgrade-to-tls-server
/// from the same handler) races the loop's first read.
async fn spawn_read_loop(
    conn_id: u64,
    read_half: UnifiedReadHalf,
    actor_handle: ActorHandle,
    shared_state: Arc<SharedTcpState>,
    is_once: bool,
    cancel_token: CancellationToken,
    tls_first: Option<tokio_rustls::TlsAcceptor>,
) {
    if let Some(acceptor) = tls_first {
        shared_state
            .tls_upgrades
            .lock()
            .await
            .insert(conn_id, acceptor);
    }
    tokio::spawn(tcp_read_loop(
        conn_id,
        read_half,
        actor_handle,
        shared_state,
        is_once,
        cancel_token,
    ));
}

async fn tcp_read_loop(
    conn_id: u64,
    mut read_half: UnifiedReadHalf,
    actor_handle: ActorHandle,
    shared_state: Arc<SharedTcpState>,
    is_once: bool,
    cancel_token: CancellationToken,
) {
    let conn_id_str = id_to_string(conn_id);
    info!(
        "tcp read loop started for conn={} (once={})",
        conn_id, is_once
    );

    let mut buf = vec![0u8; ACTIVE_READ_BUFFER_SIZE];
    let idle_timeout = shared_state.idle_timeout();
    let mut upgrades = shared_state.tls_upgrades_changed.subscribe();

    loop {
        // An upgrade requested from an on-data callback is seen here, before the
        // next read, so no bytes after that chunk are read as plain text.
        let upgrade = shared_state.tls_upgrades.lock().await.remove(&conn_id);
        if let Some(acceptor) = upgrade {
            let stream = shared_state
                .connections
                .lock()
                .await
                .get(&conn_id)
                .map(|e| e.stream.clone());
            let Some(stream) = stream else { break };
            let result = tokio::select! {
                _ = cancel_token.cancelled() => {
                    Err("tls: shutting down".to_string())
                }
                r = upgrade_active_to_tls(&stream, read_half, acceptor, TLS_HANDSHAKE_TIMEOUT) => r,
            };
            match result {
                Ok(new_read) => {
                    read_half = new_read;
                    continue;
                }
                Err(reason) => {
                    info!("tcp conn={} {}", conn_id, reason);
                    let params = Value::Tuple(vec![
                        Value::String(conn_id_str.clone()),
                        Value::String(reason),
                    ]);
                    if let Err(e) = actor_handle
                        .call_function("theater:simple/tcp-client.on-close".to_string(), params)
                        .await
                    {
                        warn!("tcp conn={} on-close callback failed: {}", conn_id, e);
                    }
                    shutdown_write_half_and_remove(&shared_state, conn_id).await;
                    break;
                }
            }
        }

        tokio::select! {
            biased;
            _ = cancel_token.cancelled() => {
                info!("tcp read loop cancelled for conn={}", conn_id);
                shutdown_write_half_and_remove(&shared_state, conn_id).await;
                break;
            }
            _ = upgrades.changed() => continue,
            // A read that yields no bytes within `idle_timeout` returns
            // Err(Elapsed); `None` => a plain read with no deadline. The timeout
            // is re-armed each iteration, so it is an inactivity timeout.
            result = async {
                match idle_timeout {
                    Some(d) => tokio::time::timeout(d, read_half.read(&mut buf)).await,
                    None => Ok(read_half.read(&mut buf).await),
                }
            } => {
                match result {
                    Err(_elapsed) => {
                        // No data for `idle_timeout` — release the FD (guards a
                        // public listener against idle-hold / slow-loris).
                        info!(
                            "tcp conn={} idle timeout ({:?}) with no data; closing",
                            conn_id, idle_timeout
                        );
                        let params = Value::Tuple(vec![
                            Value::String(conn_id_str.clone()),
                            Value::String("idle".to_string()),
                        ]);
                        if let Err(e) = actor_handle
                            .call_function(
                                "theater:simple/tcp-client.on-close".to_string(),
                                params,
                            )
                            .await
                        {
                            warn!("tcp conn={} on-close (idle) callback failed: {}", conn_id, e);
                        }
                        shutdown_write_half_and_remove(&shared_state, conn_id).await;
                        break;
                    }
                    Ok(Ok(0)) => {
                        // EOF - connection closed by peer
                        info!("tcp conn={} received EOF", conn_id);

                        // Call on-close callback
                        let params = Value::Tuple(vec![
                            Value::String(conn_id_str.clone()),
                            Value::String("eof".to_string()),
                        ]);

                        if let Err(e) = actor_handle
                            .call_function("theater:simple/tcp-client.on-close".to_string(), params)
                            .await
                        {
                            warn!("tcp conn={} on-close callback failed: {}", conn_id, e);
                        }

                        shutdown_write_half_and_remove(&shared_state, conn_id).await;
                        break;
                    }
                    Ok(Ok(n)) => {
                        // Data received - call on-data callback
                        let data = buf[..n].to_vec();
                        debug!("tcp conn={} received {} bytes, calling on-data", conn_id, n);

                        let params = Value::Tuple(vec![
                            Value::String(conn_id_str.clone()),
                            Value::List {
                                elem_type: ValueType::U8,
                                items: data.into_iter().map(Value::U8).collect(),
                            },
                        ]);

                        if let Err(e) = actor_handle
                            .call_function("theater:simple/tcp-client.on-data".to_string(), params)
                            .await
                        {
                            error!("tcp conn={} on-data callback failed: {}", conn_id, e);
                            // Continue reading even if callback fails
                        }

                        if is_once {
                            // Once mode: switch back to passive after one read
                            info!("tcp conn={} once mode complete, switching to passive", conn_id);

                            // Update the connection's data mode
                            if let Some(entry) = shared_state.connections.lock().await.get_mut(&conn_id) {
                                entry.data_mode = DataMode::Passive;
                            }
                            break;
                        }
                    }
                    Ok(Err(e)) => {
                        // Read error - connection broken
                        error!("tcp conn={} read error: {}", conn_id, e);

                        // Call on-close callback with error
                        let params = Value::Tuple(vec![
                            Value::String(conn_id_str.clone()),
                            Value::String(e.to_string()),
                        ]);

                        if let Err(e) = actor_handle
                            .call_function("theater:simple/tcp-client.on-close".to_string(), params)
                            .await
                        {
                            warn!("tcp conn={} on-close callback failed: {}", conn_id, e);
                        }

                        shutdown_write_half_and_remove(&shared_state, conn_id).await;
                        break;
                    }
                }
            }
        }
    }

    info!("tcp read loop stopped for conn={}", conn_id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};
    use theater::actor::handle::ActorHandle;
    use theater::actor::types::ActorOperation;
    use theater::messages::TheaterCommand;

    /// How long the mock target's `handle-connection-transfer` deliberately
    /// stalls before finishing. `transfer-async` must return well inside this.
    const HANDLER_DELAY: Duration = Duration::from_millis(300);

    /// Build a `SharedTcpState` holding one PENDING connection whose stream is
    /// the server side of a fresh loopback TCP pair. Returns the shared state,
    /// the connection id, the acceptor (current owner) id, and the client end
    /// of the pair (so the test can drive request/response bytes through it).
    async fn pending_conn() -> (Arc<SharedTcpState>, u64, TheaterId, tokio::net::TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (server, peer_addr) = listener.accept().await.unwrap();

        let st = Arc::new(SharedTcpState::new(None, None));
        let acceptor_id = TheaterId::generate();
        let conn_id = st.next_id();
        st.connections.lock().await.insert(
            conn_id,
            ConnectionEntry {
                stream: Arc::new(Mutex::new(StreamState::Full(Box::new(
                    UnifiedStream::Plain(server),
                )))),
                peer_addr,
                origin: ConnOrigin::Accepted("127.0.0.1:0".into()),
                owner: acceptor_id,
                state: ConnectionState::Pending,
                data_mode: DataMode::Passive,
                reader: None,
                peer_cert_sha256: None,
            },
        );
        (st, conn_id, acceptor_id, client)
    }

    /// Spawn a task that services `GetActorHandle` on `theater_tx`, answering
    /// with `handle` for `target_id` (and `None` for anyone else) — the same
    /// thing `TheaterRuntime` does for a real actor.
    fn serve_theater_tx(
        mut rx: tokio::sync::mpsc::UnboundedReceiver<TheaterCommand>,
        target_id: TheaterId,
        handle: ActorHandle,
    ) {
        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                if let TheaterCommand::GetActorHandle {
                    actor_id,
                    response_tx,
                } = cmd
                {
                    let resp = (actor_id == target_id).then(|| handle.clone());
                    let _ = response_tx.send(resp);
                }
            }
        });
    }

    /// A connection in active mode that receives no bytes within
    /// `idle_timeout` is torn down: `on-close` fires with reason "idle" and the
    /// connection is removed (its FD released). This is the FD-exhaustion guard
    /// for a client that connects (or completes the TLS handshake) then holds
    /// the connection open sending nothing.
    #[tokio::test]
    async fn idle_timeout_closes_a_silent_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Keep the client end alive but SILENT — never send a byte.
        let _client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (server, peer_addr) = listener.accept().await.unwrap();

        let idle = Duration::from_millis(300);
        let st = Arc::new(SharedTcpState::new(None, Some(idle)));
        let conn_id = st.next_id();
        let owner = TheaterId::generate();

        // Mirror the activate path: read half drives the loop, write half is
        // parked in the entry (used by the teardown to flush + close).
        let (read_half, write_half) = UnifiedStream::Plain(server).into_split();
        st.connections.lock().await.insert(
            conn_id,
            ConnectionEntry {
                stream: Arc::new(Mutex::new(StreamState::WriteOnly(write_half))),
                peer_addr,
                origin: ConnOrigin::Accepted("127.0.0.1:0".into()),
                owner,
                state: ConnectionState::Active,
                data_mode: DataMode::Active,
                reader: None,
                peer_cert_sha256: None,
            },
        );

        // Mock actor: capture the on-close callback's reason, then answer so the
        // read loop's `call_function(...).await` returns.
        let (op_tx, mut op_rx) = tokio::sync::mpsc::channel::<ActorOperation>(4);
        let (info_tx, _info_rx) = tokio::sync::mpsc::channel(4);
        let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(4);
        let actor_handle = ActorHandle::new(op_tx, info_tx, ctrl_tx);

        let reason = Arc::new(std::sync::Mutex::new(None::<String>));
        let reason_t = reason.clone();
        tokio::spawn(async move {
            if let Some(ActorOperation::CallFunctionPack {
                name,
                params,
                response_tx,
            }) = op_rx.recv().await
            {
                assert_eq!(name, "theater:simple/tcp-client.on-close");
                if let Ok(Value::Tuple(v)) = theater::pack_bridge::decode_value(&params) {
                    if let Some(Value::String(r)) = v.get(1) {
                        *reason_t.lock().unwrap() = Some(r.clone());
                    }
                }
                let _ = response_tx.send(Ok(vec![]));
            }
        });

        // Run the read loop; with no data it must close on the idle deadline.
        let st_loop = st.clone();
        let loop_task = tokio::spawn(async move {
            tcp_read_loop(
                conn_id,
                read_half,
                actor_handle,
                st_loop,
                /* is_once = */ false,
                CancellationToken::new(),
            )
            .await;
        });

        // A few idle periods is ample; if it never fires, this times out (fail).
        tokio::time::timeout(idle * 6, loop_task)
            .await
            .expect("read loop should exit on the idle timeout")
            .unwrap();

        assert_eq!(
            reason.lock().unwrap().as_deref(),
            Some("idle"),
            "on-close should fire with reason \"idle\""
        );
        assert!(
            !st.connections.lock().await.contains_key(&conn_id),
            "the idle connection should be removed (FD released)"
        );
    }

    /// (a) `transfer-async` returns before a deliberately slow target finishes
    ///     its `handle-connection-transfer`, and (b) the target then fully and
    ///     correctly handles the transferred connection (real ping/pong I/O).
    #[tokio::test]
    async fn transfer_async_returns_before_slow_target_finishes() {
        let (st, conn_id, acceptor_id, mut client) = pending_conn().await;

        // Mock target actor: operation channel serviced by a task that stalls
        // (HANDLER_DELAY), then does real I/O on the transferred connection.
        let (op_tx, mut op_rx) = tokio::sync::mpsc::channel::<ActorOperation>(4);
        let (info_tx, _info_rx) = tokio::sync::mpsc::channel(4);
        let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(4);
        let target_handle = ActorHandle::new(op_tx, info_tx, ctrl_tx);
        let target_id = TheaterId::generate();

        let started = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));

        let st_t = st.clone();
        let started_t = started.clone();
        let finished_t = finished.clone();
        let expected = conn_id;
        let target_task = tokio::spawn(async move {
            if let Some(ActorOperation::CallFunctionPack {
                name,
                params,
                response_tx,
            }) = op_rx.recv().await
            {
                assert_eq!(name, "theater:simple/tcp-client.handle-connection-transfer");
                started_t.store(true, Ordering::SeqCst);

                // The runtime hands the target the conn id as its param.
                let decoded = theater::pack_bridge::decode_value(&params).unwrap();
                let conn_str = match decoded {
                    Value::String(s) => s,
                    Value::Tuple(mut v) => match v.pop() {
                        Some(Value::String(s)) => s,
                        other => panic!("unexpected tuple param: {:?}", other),
                    },
                    other => panic!("unexpected param: {:?}", other),
                };
                assert_eq!(conn_str, expected.to_string());

                // Deliberately slow: the whole point of transfer-async is that
                // the caller has already returned by now.
                tokio::time::sleep(HANDLER_DELAY).await;

                // Prove the connection is usable by the target: read the
                // request the client sent and answer it.
                let stream_arc = {
                    let conns = st_t.connections.lock().await;
                    conns.get(&expected).unwrap().stream.clone()
                };
                {
                    let mut guard = stream_arc.lock().await;
                    if let StreamState::Full(ref mut s) = *guard {
                        let mut buf = [0u8; 4];
                        s.read_exact(&mut buf).await.unwrap();
                        assert_eq!(&buf, b"ping");
                        s.write_all(b"pong").await.unwrap();
                    } else {
                        panic!("stream not in Full state");
                    }
                }

                finished_t.store(true, Ordering::SeqCst);
                let _ = response_tx.send(Ok(vec![]));
            }
        });

        let (theater_tx, theater_rx) = tokio::sync::mpsc::unbounded_channel::<TheaterCommand>();
        serve_theater_tx(theater_rx, target_id, target_handle);
        admit(&st, target_id, None);

        // Client parks its request; the target reads it only after its stall.
        client.write_all(b"ping").await.unwrap();

        let input = Value::Tuple(vec![
            Value::String(conn_id.to_string()),
            Value::String(target_id.to_string()),
        ]);

        let t0 = Instant::now();
        do_transfer_async(st.clone(), acceptor_id, theater_tx.clone(), &input)
            .await
            .expect("transfer-async should succeed");
        let elapsed = t0.elapsed();

        // (a) It returned well before the target's slow handler could finish.
        assert!(
            elapsed < HANDLER_DELAY / 2,
            "transfer-async blocked {:?}; should return well before handler delay {:?}",
            elapsed,
            HANDLER_DELAY
        );
        assert!(
            !finished.load(Ordering::SeqCst),
            "transfer-async only returned after the target finished handling — it blocked"
        );

        // Ownership flipped synchronously on the way out.
        {
            let conns = st.connections.lock().await;
            let entry = conns.get(&conn_id).unwrap();
            assert_eq!(
                entry.owner, target_id,
                "ownership should be flipped to target"
            );
            assert_eq!(
                entry.state,
                ConnectionState::Active,
                "conn should be active"
            );
        }

        // (b) The target still handles the connection to completion afterward.
        let mut resp = [0u8; 4];
        client.read_exact(&mut resp).await.unwrap();
        assert_eq!(&resp, b"pong", "target should have answered over the conn");

        target_task.await.unwrap();
        assert!(
            started.load(Ordering::SeqCst) && finished.load(Ordering::SeqCst),
            "target handler should have run start-to-finish"
        );
    }

    /// If the target's `handle-connection-transfer` traps (its operation
    /// channel drops the response without answering), the detached path must
    /// close and remove the connection from the shared map.
    /// Register `id` as a tcp transfer target with `allowed_listen`, as its
    /// handler's host-function registration does.
    fn admit(st: &SharedTcpState, id: TheaterId, allowed_listen: Option<Vec<String>>) {
        st.receivers.lock().unwrap().insert(
            id,
            TcpReceiver {
                allowed_listen,
                allowed_connect: None,
            },
        );
    }

    #[tokio::test]
    async fn transfer_needs_the_capability_on_the_receiving_side() {
        let (st, conn_id, acceptor_id, _client) = pending_conn().await;
        let target_id = TheaterId::generate();
        // A target that never answers: only the refusals are under test here,
        // and they must come before anything is dispatched.
        let (op_tx, _op_rx) = tokio::sync::mpsc::channel::<ActorOperation>(4);
        let (info_tx, _info_rx) = tokio::sync::mpsc::channel(4);
        let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(4);
        let (theater_tx, theater_rx) = tokio::sync::mpsc::unbounded_channel::<TheaterCommand>();
        serve_theater_tx(
            theater_rx,
            target_id,
            ActorHandle::new(op_tx, info_tx, ctrl_tx),
        );
        let input = Value::Tuple(vec![
            Value::String(conn_id.to_string()),
            Value::String(target_id.to_string()),
        ]);
        let refused = |r: Result<Value, Value>, want: &str| {
            let Err(Value::String(e)) = r else {
                panic!("transfer should be refused: {r:?}")
            };
            assert!(
                e.starts_with("transfer refused: target") && e.contains(want),
                "{e}"
            );
        };

        // No tcp handler on the target.
        refused(
            do_transfer_async(st.clone(), acceptor_id, theater_tx.clone(), &input).await,
            "has no tcp handler",
        );
        // A target whose allowlist does not admit the listen address.
        admit(&st, target_id, Some(vec!["127.0.0.1:9".into()]));
        refused(
            do_transfer_async(st.clone(), acceptor_id, theater_tx.clone(), &input).await,
            "listen to 127.0.0.1:0 not allowed",
        );
        // Refusals leave the connection with its owner, still pending.
        {
            let conns = st.connections.lock().await;
            let e = conns.get(&conn_id).expect("connection kept");
            assert_eq!(e.owner, acceptor_id);
            assert!(matches!(e.state, ConnectionState::Pending));
        }
        // An allowlist that admits it.
        admit(&st, target_id, Some(vec!["127.0.0.1".into()]));
        do_transfer_async(st.clone(), acceptor_id, theater_tx.clone(), &input)
            .await
            .expect("an admitted target takes the connection");
        assert_eq!(st.connections.lock().await[&conn_id].owner, target_id);
    }

    #[test]
    fn outbound_connections_are_checked_against_allowed_connect() {
        let st = SharedTcpState::new(None, None);
        let target = TheaterId::generate();
        st.receivers.lock().unwrap().insert(
            target,
            TcpReceiver {
                allowed_listen: Some(vec![]),
                allowed_connect: Some(vec!["db.internal:5432".into()]),
            },
        );
        st.check_receiver(target, &ConnOrigin::Connected("db.internal:5432".into()))
            .unwrap();
        assert!(st
            .check_receiver(target, &ConnOrigin::Connected("10.0.0.5:5432".into()))
            .is_err());
        assert!(st
            .check_receiver(target, &ConnOrigin::Accepted("127.0.0.1:80".into()))
            .is_err());
    }

    #[tokio::test]
    async fn transfer_async_cleans_up_on_target_crash() {
        let (st, conn_id, acceptor_id, _client) = pending_conn().await;

        let (op_tx, mut op_rx) = tokio::sync::mpsc::channel::<ActorOperation>(4);
        let (info_tx, _info_rx) = tokio::sync::mpsc::channel(4);
        let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(4);
        let target_handle = ActorHandle::new(op_tx, info_tx, ctrl_tx);
        let target_id = TheaterId::generate();

        // Crashing target: receive the call, drop the responder without
        // answering — call_function then observes a closed channel (Err).
        tokio::spawn(async move {
            if let Some(ActorOperation::CallFunctionPack { response_tx, .. }) = op_rx.recv().await {
                drop(response_tx);
            }
        });

        let (theater_tx, theater_rx) = tokio::sync::mpsc::unbounded_channel::<TheaterCommand>();
        serve_theater_tx(theater_rx, target_id, target_handle);
        admit(&st, target_id, None);

        let input = Value::Tuple(vec![
            Value::String(conn_id.to_string()),
            Value::String(target_id.to_string()),
        ]);

        do_transfer_async(st.clone(), acceptor_id, theater_tx.clone(), &input)
            .await
            .expect("transfer-async returns Ok even when the target will crash");

        // The detached task should observe the crash and remove the conn.
        let mut removed = false;
        for _ in 0..100 {
            if st.connections.lock().await.get(&conn_id).is_none() {
                removed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            removed,
            "a crashed transfer-async handoff should close + remove the connection"
        );
    }

    /// Build a matching server `TlsAcceptor` + client `TlsConnector` from a
    /// fresh self-signed cert for "localhost". The client skips verification
    /// (reuses the handler's own `NoVerifier`), which is fine for a loopback
    /// test — we only care that the handshake completes.
    fn test_tls_pair() -> (tokio_rustls::TlsAcceptor, tokio_rustls::TlsConnector) {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_der = CertificateDer::from(certified.cert.der().to_vec());
        let key_der = PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der());

        let server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], PrivateKeyDer::Pkcs8(key_der))
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));

        let client_config = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(tls::NoVerifier))
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));

        (acceptor, connector)
    }

    /// Call one tcp host function on a handler, as an actor would.
    async fn call_tcp(handler: &mut dyn Handler, verb: &str, input: Value) -> Value {
        let mut imports = theater::pack_bridge::HostImports::new();
        let mut ctx = theater::handler::HandlerContext::new();
        ctx.actor_id = Some(TheaterId::generate());
        let (theater_tx, _theater_rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.theater_tx = Some(theater_tx);
        handler
            .register_host_functions(&mut imports, &mut ctx)
            .unwrap();
        let import = imports
            .imports()
            .iter()
            .find(|i| i.function == verb)
            .unwrap();
        (import.func)(input).await.unwrap()
    }

    /// Register a handler's host functions once, as one actor, and return a
    /// caller for them: unlike `call_tcp`, every call is the same actor, so it
    /// can use a connection an earlier call made.
    fn one_actor(
        handler: &mut dyn Handler,
    ) -> impl Fn(&str, Value) -> std::pin::Pin<Box<dyn std::future::Future<Output = Value> + Send>>
    {
        let mut imports = theater::pack_bridge::HostImports::new();
        let mut ctx = theater::handler::HandlerContext::new();
        ctx.actor_id = Some(TheaterId::generate());
        let (theater_tx, _theater_rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.theater_tx = Some(theater_tx);
        handler
            .register_host_functions(&mut imports, &mut ctx)
            .unwrap();
        let imports = Arc::new(imports);
        move |verb: &str, input: Value| {
            let imports = imports.clone();
            let verb = verb.to_string();
            Box::pin(async move {
                let import = imports
                    .imports()
                    .iter()
                    .find(|i| i.function == verb)
                    .unwrap();
                (import.func)(input).await.unwrap()
            })
        }
    }

    fn ok_string(v: Value) -> String {
        match v {
            Value::Result {
                value: Ok(inner), ..
            } => match *inner {
                Value::String(s) => s,
                other => panic!("expected a string, got {other:?}"),
            },
            other => panic!("expected ok, got {other:?}"),
        }
    }

    /// 0325: after a client TLS handshake an actor reads the server's leaf
    /// certificate's sha256, the value root's way in and hosts sign over: the
    /// certificate's own hash (here also the pin that verified it). A plain
    /// connection has none.
    #[tokio::test]
    async fn peer_cert_sha256_is_the_servers_certificate() {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        use sha2::Digest;
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let der = certified.cert.der().to_vec();
        let want: String = sha2::Sha256::digest(&der)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let server = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(der)],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der())),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
        let tls_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tls_addr = tls_listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = tls_listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    if let Ok(mut tls) = acceptor.accept(tcp).await {
                        let mut b = [0u8; 1];
                        let _ = tls.read(&mut b).await;
                    }
                });
            }
        });
        let plain_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let plain_addr = plain_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((tcp, _)) = plain_listener.accept().await {
                held.push(tcp);
            }
        });

        let mut tls_handler = TcpHandler::new(TcpHandlerConfig {
            client_tls: Some(ClientTlsConfig {
                enabled: true,
                ca_cert: None,
                skip_verify: false,
                pin_sha256: Some(want.clone()),
                auto_handshake: true,
            }),
            ..Default::default()
        });
        let call = one_actor(&mut tls_handler);
        let id = ok_string(call("connect", Value::String(tls_addr.to_string())).await);
        assert_eq!(
            ok_string(call("peer-cert-sha256", Value::String(id)).await),
            want
        );

        // the same after a plain connect upgraded with upgrade-to-tls-client
        let mut starttls_handler = TcpHandler::new(TcpHandlerConfig {
            client_tls: Some(ClientTlsConfig {
                enabled: true,
                ca_cert: None,
                skip_verify: false,
                pin_sha256: Some(want.clone()),
                auto_handshake: false,
            }),
            ..Default::default()
        });
        let call = one_actor(&mut starttls_handler);
        let id = ok_string(call("connect", Value::String(tls_addr.to_string())).await);
        let upgraded = call(
            "upgrade-to-tls-client",
            Value::Tuple(vec![
                Value::String(id.clone()),
                Value::String("localhost".into()),
            ]),
        )
        .await;
        assert!(
            matches!(upgraded, Value::Result { value: Ok(_), .. }),
            "{upgraded:?}"
        );
        assert_eq!(
            ok_string(call("peer-cert-sha256", Value::String(id)).await),
            want
        );

        let mut plain_handler = TcpHandler::new(TcpHandlerConfig::default());
        let call = one_actor(&mut plain_handler);
        let id = ok_string(call("connect", Value::String(plain_addr.to_string())).await);
        match call("peer-cert-sha256", Value::String(id)).await {
            Value::Result { value: Err(e), .. } => {
                assert!(
                    matches!(&*e, Value::String(s) if s.contains("no client TLS session")),
                    "{e:?}"
                )
            }
            other => panic!("a plain connection has no peer certificate: {other:?}"),
        }
    }

    fn refused(result: &Value, verb: &str) -> bool {
        matches!(result, Value::Result { value: Err(e), .. }
            if matches!(&**e, Value::String(s)
                if s.starts_with("TLS is configured but unusable") && s.ends_with(&format!("refusing to {verb}"))))
    }

    /// A TLS listener whose certificate can't be read refuses to listen, rather
    /// than listen in plaintext on what should be a TLS port; the same for a
    /// client whose TLS config can't be built. Both for the host's template and
    /// for an actor's own [[handler]] block (0309).
    #[tokio::test]
    async fn unusable_tls_refuses_to_listen_or_connect() {
        let missing = std::path::PathBuf::from("/nonexistent/0309/cert.pem");
        let server = TcpHandlerConfig {
            server_tls: Some(ServerTlsConfig {
                enabled: true,
                cert: missing.clone(),
                key: missing.clone(),
                auto_handshake: true,
            }),
            ..Default::default()
        };
        let mut template = TcpHandler::new(server.clone());
        let r = call_tcp(&mut template, "listen", Value::String("127.0.0.1:0".into())).await;
        assert!(refused(&r, "listen"), "{r:?}");

        let mut instance = TcpHandler::new(TcpHandlerConfig::default())
            .create_instance(Some(&HandlerConfig::new("tcp", &server)));
        let r = call_tcp(
            instance.as_mut(),
            "listen",
            Value::String("127.0.0.1:0".into()),
        )
        .await;
        assert!(refused(&r, "listen"), "{r:?}");

        let client = TcpHandlerConfig {
            client_tls: Some(ClientTlsConfig {
                enabled: true,
                ca_cert: Some(missing),
                skip_verify: false,
                pin_sha256: None,
                auto_handshake: true,
            }),
            ..Default::default()
        };
        let mut template = TcpHandler::new(client);
        let r = call_tcp(
            &mut template,
            "connect",
            Value::String("127.0.0.1:9".into()),
        )
        .await;
        assert!(refused(&r, "connect"), "{r:?}");

        // A config that asks for no TLS gets past the check (here it stops later,
        // with no actor set up to accept for).
        let mut plain = TcpHandler::new(TcpHandlerConfig::default());
        let r = call_tcp(&mut plain, "listen", Value::String("127.0.0.1:0".into())).await;
        assert!(!refused(&r, "listen"), "{r:?}");
    }

    /// `connect_timeout_secs` and `client_handshake_timeout_secs`: unset is the
    /// default, `0` is no deadline, anything else is that many seconds.
    #[test]
    fn deadline_secs_reads_unset_zero_and_seconds() {
        assert_eq!(deadline_secs(None, CONNECT_TIMEOUT), Some(CONNECT_TIMEOUT));
        assert_eq!(deadline_secs(Some(0), CONNECT_TIMEOUT), None);
        assert_eq!(
            deadline_secs(Some(3), CONNECT_TIMEOUT),
            Some(Duration::from_secs(3))
        );
    }

    /// A peer that never answers the SYN: a listener with a backlog of 0 that
    /// never accepts. Once its queue is full the kernel drops further SYNs, so a
    /// connect stalls, and `connect_within` must give up at its deadline rather
    /// than wait for the kernel's retries (minutes) (0303).
    #[tokio::test]
    async fn connect_gives_up_on_a_peer_that_never_answers() {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(0).unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        const DEADLINE: Duration = Duration::from_millis(300);

        // Fill the accept queue (it holds one or two); keep those connections.
        let mut held = Vec::new();
        let mut stalled = None;
        for _ in 0..16 {
            let t0 = Instant::now();
            match connect_within(&addr, Some(DEADLINE)).await {
                Ok(s) => held.push(s),
                Err(e) => {
                    stalled = Some((e, t0.elapsed()));
                    break;
                }
            }
        }
        let (e, took) = stalled.expect("the accept queue never filled");
        assert!(
            e.starts_with("timeout: connect to"),
            "unexpected error: {e}"
        );
        assert!(took >= DEADLINE, "gave up early, after {took:?}");
        assert!(
            took < Duration::from_secs(3),
            "gave up late, after {took:?}"
        );
        drop(listener);
    }

    /// A server that accepts the TCP connection and then says nothing: the
    /// client handshake must give up at its deadline, dropping (closing) the
    /// connection, rather than hold the caller indefinitely (0303).
    #[tokio::test]
    async fn client_handshake_gives_up_on_a_silent_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            // Say nothing; return when the client closes (read 0) or errors.
            let mut buf = [0u8; 1024];
            loop {
                match tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => continue,
                }
            }
        });
        let (_acceptor, connector) = test_tls_pair();
        let tcp = TcpStream::connect(addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        const DEADLINE: Duration = Duration::from_millis(300);
        let t0 = Instant::now();
        let r = client_handshake_within(&connector, name, tcp, Some(DEADLINE)).await;
        let took = t0.elapsed();
        let Err(e) = r else {
            panic!("a silent server's handshake succeeded");
        };
        assert!(
            e.starts_with("timeout: TLS handshake"),
            "unexpected error: {e}"
        );
        assert!(took >= DEADLINE, "gave up early, after {took:?}");
        assert!(
            took < Duration::from_secs(3),
            "gave up late, after {took:?}"
        );
        // The connection was dropped: the silent server sees it close.
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("the connection stayed open after the deadline")
            .unwrap();
    }

    /// A stalling TLS client (opens the TCP connection but never sends a
    /// ClientHello) must NOT wedge the accept loop: a well-behaved client that
    /// connects afterward is still accepted and served promptly, and the bad
    /// connection is dropped once the bounded handshake timeout fires.
    ///
    /// This is the regression test for the S1 bug where the TLS handshake ran
    /// inline on the accept loop, so one slow/malformed client stalled every
    /// subsequent accept (a bad handshake stalled prod ~90s).
    #[tokio::test]
    async fn stalled_tls_handshake_does_not_wedge_accept_loop() {
        // Short handshake timeout so the slow-loris path resolves fast in-test.
        const HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(500);

        let (acceptor, connector) = test_tls_pair();
        let tls_ctx = Arc::new(Some(TlsContext {
            client_connector: Some(connector.clone()),
            server_acceptor: Some(acceptor),
            client_auto_handshake: true,
            server_auto_handshake: true,
            client_handshake_timeout: None,
        }));

        let st = Arc::new(SharedTcpState::new(None, None));
        let actor_id = TheaterId::generate();

        // Mock actor: records every handle-connection dispatch (proves the conn
        // was accepted, handshaked, inserted, and dispatched).
        let (op_tx, mut op_rx) = tokio::sync::mpsc::channel::<ActorOperation>(8);
        let (info_tx, _info_rx) = tokio::sync::mpsc::channel(4);
        let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(4);
        let actor_handle = ActorHandle::new(op_tx, info_tx, ctrl_tx);

        let served = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let served_t = served.clone();
        tokio::spawn(async move {
            while let Some(op) = op_rx.recv().await {
                if let ActorOperation::CallFunctionPack {
                    name,
                    params,
                    response_tx,
                } = op
                {
                    assert_eq!(name, "theater:simple/tcp-client.handle-connection");
                    let decoded = theater::pack_bridge::decode_value(&params).unwrap();
                    let conn_str = match decoded {
                        Value::String(s) => s,
                        Value::Tuple(mut v) => match v.pop() {
                            Some(Value::String(s)) => s,
                            other => panic!("unexpected tuple param: {:?}", other),
                        },
                        other => panic!("unexpected param: {:?}", other),
                    };
                    served_t.lock().await.push(conn_str);
                    let _ = response_tx.send(Ok(vec![]));
                }
            }
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cancel = CancellationToken::new();
        tokio::spawn(run_accept_loop(
            listener,
            1, // listener_id
            "127.0.0.1:0".into(),
            cancel.clone(),
            tls_ctx.clone(),
            st.clone(),
            actor_id,
            actor_handle,
            HANDSHAKE_TIMEOUT,
        ));

        // Connection A: slow loris — establish TCP, then send nothing. The
        // server accepts the TCP connection and its per-conn task stalls in the
        // TLS handshake.
        let mut a = TcpStream::connect(addr).await.unwrap();
        // Let the accept loop pick up A and start its (stalling) handshake.
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Connection B: a well-behaved TLS client opened WHILE A is stalling.
        let t0 = Instant::now();
        let b_tcp = TcpStream::connect(addr).await.unwrap();
        let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let mut b_tls = connector.connect(server_name, b_tcp).await.unwrap();

        // B must be served promptly — well before A's handshake timeout could
        // fire. If the accept loop were blocked on A's inline handshake (the old
        // bug), B would not be accepted until A resolved (i.e. the timeout).
        let mut served_b = false;
        while t0.elapsed() < Duration::from_millis(300) {
            if !served.lock().await.is_empty() {
                served_b = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            served_b,
            "well-behaved client B was not served while A stalled — accept loop wedged"
        );
        assert!(
            t0.elapsed() < HANDSHAKE_TIMEOUT,
            "B was served only after A's handshake-timeout window ({:?}) — accept loop was blocked",
            HANDSHAKE_TIMEOUT
        );
        assert_eq!(
            served.lock().await.len(),
            1,
            "exactly one connection (B) should have been served; A never completed its handshake"
        );

        // Slow-loris timeout: once A's handshake times out, its per-conn task
        // returns and drops A's socket. The client observes EOF (or a reset).
        let mut buf = [0u8; 1];
        match tokio::time::timeout(Duration::from_secs(2), a.read(&mut buf)).await {
            Ok(Ok(0)) => {}  // clean EOF — server dropped the timed-out conn
            Ok(Err(_)) => {} // reset is also an acceptable "dropped" signal
            Ok(Ok(n)) => panic!(
                "expected EOF on the timed-out slow-loris conn, got {} bytes",
                n
            ),
            Err(_) => panic!(
                "slow-loris connection was not dropped within 2s — handshake timeout did not fire"
            ),
        }

        // A was dropped and never inserted; the map holds only the served conn B.
        assert_eq!(
            st.connections.lock().await.len(),
            1,
            "connections map should hold only B; the stalled conn A must have been dropped, not inserted"
        );

        cancel.cancel();
        let _ = b_tls.shutdown().await;
    }

    /// `is-tls` reads the live stream variant as ground truth: a plain
    /// connection reports `false`, a TLS connection (either handshake side)
    /// reports `true`, the answer survives the read half being taken for
    /// active mode (`WriteOnly`), and a torn-down stream reports `None`.
    #[tokio::test]
    async fn is_tls_reports_ground_truth_stream_encryption() {
        // --- plain: Full and WriteOnly both report false ---
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();

        let plain = StreamState::Full(Box::new(UnifiedStream::Plain(server)));
        assert_eq!(plain.is_tls(), Some(false), "plain Full must report false");

        let (_r, w) = UnifiedStream::Plain(client).into_split();
        let plain_wo = StreamState::WriteOnly(w);
        assert_eq!(
            plain_wo.is_tls(),
            Some(false),
            "plain WriteOnly must report false"
        );

        // --- tls: both handshake sides report true, in Full and WriteOnly ---
        let (acceptor, connector) = test_tls_pair();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();

        let (server_tls_stream, client_tls_stream) = tokio::join!(
            async {
                let (tcp, _) = listener.accept().await.unwrap();
                acceptor.accept(tcp).await.unwrap()
            },
            async {
                let tcp = TcpStream::connect(addr).await.unwrap();
                connector.connect(server_name, tcp).await.unwrap()
            }
        );

        let server_tls = StreamState::Full(Box::new(UnifiedStream::ServerTls(server_tls_stream)));
        assert_eq!(
            server_tls.is_tls(),
            Some(true),
            "server-side TLS Full must report true"
        );

        let (_r, w) = UnifiedStream::ClientTls(client_tls_stream).into_split();
        let client_tls_wo = StreamState::WriteOnly(w);
        assert_eq!(
            client_tls_wo.is_tls(),
            Some(true),
            "client-side TLS WriteOnly must report true"
        );

        // --- closed: no stream left to report on ---
        assert_eq!(
            StreamState::Closed.is_tls(),
            None,
            "closed stream must report None"
        );
    }

    // The fd-leak regression gate: cancelling an accept loop and JOINing its
    // task releases the listener fd, so the port is immediately rebindable. The
    // listen() fd lives ONLY in the accept-loop task — without the join (what
    // the handler shutdown cleanup now does) a stop-then-rebind races the fd
    // drop → EADDRINUSE (the supervisor-restart bug).
    #[tokio::test]
    async fn accept_loop_releases_listener_fd_on_cancel_join() {
        // Grab a free port, then hand that exact addr to the accept loop.
        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);

        let listener = TcpListener::bind(addr).await.unwrap();
        let st = Arc::new(SharedTcpState::new(None, None));
        let actor_id = TheaterId::generate();
        let (op_tx, _op_rx) = tokio::sync::mpsc::channel::<ActorOperation>(4);
        let (info_tx, _info_rx) = tokio::sync::mpsc::channel(4);
        let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(4);
        let actor_handle = ActorHandle::new(op_tx, info_tx, ctrl_tx);
        let tls_ctx = Arc::new(None);
        let cancel = CancellationToken::new();

        let handle = tokio::spawn(run_accept_loop(
            listener,
            1,
            "127.0.0.1:0".into(),
            cancel.clone(),
            tls_ctx,
            st,
            actor_id,
            actor_handle,
            Duration::from_secs(10),
        ));

        // While the loop holds the listener, the addr must NOT rebind.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            TcpListener::bind(addr).await.is_err(),
            "port must be held by the live accept loop"
        );

        // Cancel + JOIN: the loop returns and drops the TcpListener.
        cancel.cancel();
        let _ = handle.await;

        // fd released → rebind succeeds.
        assert!(
            TcpListener::bind(addr).await.is_ok(),
            "port must be free after the accept loop is cancelled and joined"
        );
    }

    // `close-listener` ends the accept loop `listen` started, which holds the
    // socket: the port is free once it returns, and only its owner may.
    #[tokio::test]
    async fn close_listener_frees_the_port_for_its_owner_only() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let st = Arc::new(SharedTcpState::new(None, None));
        let owner = TheaterId::generate();
        let (op_tx, _op_rx) = tokio::sync::mpsc::channel::<ActorOperation>(4);
        let (info_tx, _info_rx) = tokio::sync::mpsc::channel(4);
        let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(4);
        let accept_loop = tokio::spawn(run_accept_loop(
            listener,
            1,
            "127.0.0.1:0".into(),
            CancellationToken::new(),
            Arc::new(None),
            st.clone(),
            owner,
            ActorHandle::new(op_tx, info_tx, ctrl_tx),
            Duration::from_secs(10),
        ));
        st.accept_tasks.lock().await.insert(1, (owner, accept_loop));

        let other = close_listener(&st, TheaterId::generate(), 1).await;
        assert!(format!("{other:?}").contains("not owned"), "{other:?}");
        assert!(TcpListener::bind(addr).await.is_err(), "still listening");

        assert!(close_listener(&st, owner, 1).await.is_ok());
        assert!(TcpListener::bind(addr).await.is_ok(), "the port is free");
        let again = close_listener(&st, owner, 1).await;
        assert!(format!("{again:?}").contains("not found"), "{again:?}");
    }

    #[test]
    fn test_tcp_handler_creation() {
        let config = TcpHandlerConfig::default();
        let handler = TcpHandler::new(config);

        assert_eq!(handler.name(), "tcp");
        assert_eq!(
            handler.imports(),
            Some(vec!["theater:simple/tcp".to_string()])
        );
        assert_eq!(
            handler.exports(),
            Some(vec!["theater:simple/tcp-client".to_string()])
        );
    }

    #[test]
    fn test_tcp_handler_clone_shares_state() {
        let config = TcpHandlerConfig::default();
        let handler = TcpHandler::new(config);
        let cloned = handler.create_instance(None);

        // Both should have the same name
        assert_eq!(cloned.name(), "tcp");

        // The key test: shared_state Arc should be the same
        // (We can't easily test this without exposing internals, but the
        // implementation clones the Arc, not the data)
    }

    #[test]
    fn test_shared_state_idle_timeout_set_get() {
        let st = SharedTcpState::new(None, None);
        assert_eq!(st.idle_timeout(), None);
        st.set_idle_timeout(Some(Duration::from_secs(5)));
        assert_eq!(st.idle_timeout(), Some(Duration::from_secs(5)));
        st.set_idle_timeout(None);
        assert_eq!(st.idle_timeout(), None, "0 ms must read back as disabled");
    }

    #[test]
    fn test_instance_timeouts_set_get() {
        let to = InstanceTimeouts::default();
        assert_eq!(to.read(), None, "disabled by default (opt-in)");
        assert_eq!(to.write(), None, "disabled by default (opt-in)");
        to.set_read(Some(Duration::from_millis(250)));
        to.set_write(Some(Duration::from_millis(300)));
        assert_eq!(to.read(), Some(Duration::from_millis(250)));
        assert_eq!(to.write(), Some(Duration::from_millis(300)));
        to.set_read(None);
        assert_eq!(to.read(), None, "0 ms must read back as disabled");
    }

    /// Each actor's instance gets its own bounds: one actor setting a read or
    /// write timeout must not change another's (they used to share one).
    #[test]
    fn test_create_instance_timeouts_are_per_actor() {
        let template = TcpHandler::new(TcpHandlerConfig::default());
        let a = template.new_instance(None);
        let b = template.new_instance(None);
        a.timeouts.set_read(Some(Duration::from_millis(5)));
        a.timeouts.set_write(Some(Duration::from_millis(7)));
        assert_eq!(
            b.timeouts.read(),
            None,
            "b's read bound must not follow a's"
        );
        assert_eq!(
            b.timeouts.write(),
            None,
            "b's write bound must not follow a's"
        );
        assert!(
            Arc::ptr_eq(&a.shared_state, &b.shared_state),
            "connections stay shared, for transfer"
        );
    }

    /// send()'s bound end to end (lux): to a peer that never reads, a bounded send
    /// errs with "timeout:" within the bound, and the connection is closed and
    /// removed, not left half-written for a later send.
    #[tokio::test]
    async fn send_bounded_times_out_and_closes_the_connection() {
        let (st, conn_id, _owner, _client) = pending_conn().await; // the client never reads
        let stream_arc = st
            .connections
            .lock()
            .await
            .get(&conn_id)
            .unwrap()
            .stream
            .clone();
        let big = vec![0u8; 64 * 1024 * 1024];
        let t0 = std::time::Instant::now();
        let r = send_bounded(
            &st,
            conn_id,
            &stream_arc,
            &big,
            Some(Duration::from_millis(300)),
        )
        .await;
        match r {
            Err(Value::String(e)) => assert!(e.starts_with("timeout:"), "{e}"),
            other => panic!("expected a timeout, got {other:?}"),
        }
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "took {:?}",
            t0.elapsed()
        );
        assert!(
            st.connections.lock().await.get(&conn_id).is_none(),
            "the timed-out connection is still registered"
        );
    }

    /// The same over TLS (tova): with the peer's window shut, rustls holds
    /// unsent records, so a graceful TLS close would wait to flush them, #264's
    /// hang again. The timed-out send must return within the bound and drop the
    /// connection without that shutdown.
    #[tokio::test]
    async fn send_bounded_over_tls_to_a_deaf_peer_returns_and_drops() {
        let (acceptor, connector) = test_tls_pair();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
            let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
            let tls = connector.connect(name, tcp).await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await; // handshaken, never reads
            drop(tls);
        });
        let (tcp, peer_addr) = listener.accept().await.unwrap();
        let server = acceptor.accept(tcp).await.unwrap();
        let st = Arc::new(SharedTcpState::new(None, None));
        let conn_id = st.next_id();
        let stream_arc = Arc::new(Mutex::new(StreamState::Full(Box::new(
            UnifiedStream::ServerTls(server),
        ))));
        st.connections.lock().await.insert(
            conn_id,
            ConnectionEntry {
                stream: stream_arc.clone(),
                peer_addr,
                origin: ConnOrigin::Accepted("127.0.0.1:0".into()),
                owner: TheaterId::generate(),
                state: ConnectionState::Active,
                data_mode: DataMode::Passive,
                reader: None,
                peer_cert_sha256: None,
            },
        );
        let big = vec![0u8; 64 * 1024 * 1024];
        let t0 = std::time::Instant::now();
        let r = tokio::time::timeout(
            Duration::from_secs(10),
            send_bounded(
                &st,
                conn_id,
                &stream_arc,
                &big,
                Some(Duration::from_millis(300)),
            ),
        )
        .await
        .expect("a timed-out TLS send must return, not hang in a graceful close");
        match r {
            Err(Value::String(e)) => assert!(e.starts_with("timeout:"), "{e}"),
            other => panic!("expected a timeout, got {other:?}"),
        }
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "took {:?}",
            t0.elapsed()
        );
        assert!(
            st.connections.lock().await.get(&conn_id).is_none(),
            "still registered"
        );
        assert!(
            matches!(*stream_arc.lock().await, StreamState::Closed),
            "the stream wasn't dropped"
        );
        client.abort();
    }

    /// 0322: an *active* connection's timed-out send must close the socket.
    /// Its read loop holds the read half, and a TLS stream's halves share one
    /// socket, so dropping the write half alone left the socket open: the peer
    /// never saw a close (server2's 3-minute silence) and the server kept a
    /// read task and an fd per cut. Now the read loop ends within a second of
    /// the timeout, and the client reads to the end of the stream.
    #[tokio::test]
    async fn a_timed_out_send_on_an_active_connection_closes_the_socket() {
        let (acceptor, connector) = test_tls_pair();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (start_reading, reading) = tokio::sync::oneshot::channel::<()>();
        let client = tokio::spawn(async move {
            let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
            let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
            let mut tls = connector.connect(name, tcp).await.unwrap();
            let _ = reading.await; // deaf until the server's send has timed out
            let mut buf = vec![0u8; 64 * 1024];
            // whatever was buffered, then the end: EOF, or an error for a close
            // without close_notify; either way the read must finish
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Ok(n) = tls.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                }
            })
            .await
            .is_ok()
        });
        let (tcp, peer_addr) = listener.accept().await.unwrap();
        let server = acceptor.accept(tcp).await.unwrap();

        // the activate path: write half in the entry, read half in the loop
        let st = Arc::new(SharedTcpState::new(None, None));
        let conn_id = st.next_id();
        let (read_half, write_half) = UnifiedStream::ServerTls(server).into_split();
        let stream_arc = Arc::new(Mutex::new(StreamState::WriteOnly(write_half)));
        let reader = CancellationToken::new();
        st.connections.lock().await.insert(
            conn_id,
            ConnectionEntry {
                stream: stream_arc.clone(),
                peer_addr,
                origin: ConnOrigin::Accepted("127.0.0.1:0".into()),
                owner: TheaterId::generate(),
                state: ConnectionState::Active,
                data_mode: DataMode::Active,
                reader: Some(reader.clone()),
                peer_cert_sha256: None,
            },
        );
        // a mock actor that answers any callback
        let (op_tx, mut op_rx) = tokio::sync::mpsc::channel::<ActorOperation>(4);
        let (info_tx, _info_rx) = tokio::sync::mpsc::channel(4);
        let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(4);
        tokio::spawn(async move {
            while let Some(ActorOperation::CallFunctionPack { response_tx, .. }) =
                op_rx.recv().await
            {
                let _ = response_tx.send(Ok(vec![]));
            }
        });
        let loop_task = tokio::spawn(tcp_read_loop(
            conn_id,
            read_half,
            ActorHandle::new(op_tx, info_tx, ctrl_tx),
            st.clone(),
            false,
            reader,
        ));

        let big = vec![0u8; 64 * 1024 * 1024];
        let r = send_bounded(
            &st,
            conn_id,
            &stream_arc,
            &big,
            Some(Duration::from_millis(300)),
        )
        .await;
        assert!(
            matches!(r, Err(Value::String(ref e)) if e.starts_with("timeout:")),
            "{r:?}"
        );
        // the read loop ends (releasing the read half, so the socket closes)
        tokio::time::timeout(Duration::from_secs(1), loop_task)
            .await
            .expect("the read loop must end within a second of the timeout")
            .unwrap();
        assert!(
            st.connections.lock().await.get(&conn_id).is_none(),
            "still registered"
        );
        // and the client, reading now, reaches the end of the stream
        let _ = start_reading.send(());
        assert!(
            client.await.unwrap(),
            "the client never saw the connection close"
        );
    }

    /// The lock wait is inside the bound too (tova): with the stream's lock
    /// held elsewhere (a passive receive with no read timeout), a bounded send
    /// gives up in time, writes nothing, and leaves the connection alone.
    #[tokio::test]
    async fn send_bounded_gives_up_on_a_held_lock_and_keeps_the_connection() {
        let (st, conn_id, _owner, _client) = pending_conn().await;
        let stream_arc = st
            .connections
            .lock()
            .await
            .get(&conn_id)
            .unwrap()
            .stream
            .clone();
        let held = stream_arc.clone().lock_owned().await; // as a blocked receive would
        let t0 = std::time::Instant::now();
        let r = send_bounded(
            &st,
            conn_id,
            &stream_arc,
            b"hi",
            Some(Duration::from_millis(200)),
        )
        .await;
        match r {
            Err(Value::String(e)) => assert!(
                e.starts_with("timeout:") && e.contains("nothing was sent"),
                "{e}"
            ),
            other => panic!("expected a busy timeout, got {other:?}"),
        }
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "took {:?}",
            t0.elapsed()
        );
        drop(held);
        assert!(
            st.connections.lock().await.get(&conn_id).is_some(),
            "a send that wrote nothing must not close"
        );
    }

    /// send()'s bound: a peer that never reads lets the kernel buffers fill,
    /// and the bounded write then gives up with "timeout:" instead of hanging.
    #[tokio::test]
    async fn write_all_bounded_times_out_on_a_peer_that_never_reads() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _held = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await; // accepted, never read
            drop(sock);
        });
        let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
        let big = vec![0u8; 64 * 1024 * 1024]; // far more than both socket buffers
        let t0 = std::time::Instant::now();
        let r = write_all_bounded(&mut c, &big, Some(Duration::from_millis(300))).await;
        assert_eq!(r, Err(SendFailure::Timeout));
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "took {:?}",
            t0.elapsed()
        );
    }

    /// The bounded read used by `receive()`: a silent peer must trip the
    /// `"timeout:"` error (not block forever), while a peer that sends data is
    /// read normally and an EOF is `Ok(0)`.
    #[tokio::test]
    async fn read_once_bounded_times_out_on_silent_peer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        let cancel = CancellationToken::new();

        // Silent peer + a bound → "timeout:" error (and it returns promptly,
        // not after the test harness times out).
        let mut buf = vec![0u8; 64];
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            read_once_bounded(
                &mut server,
                &mut buf,
                Some(Duration::from_millis(150)),
                &cancel,
                1,
            ),
        )
        .await
        .expect("read_once_bounded must return on its own timeout, not hang")
        .expect_err("a silent peer must produce an error");
        match err {
            Value::String(s) => assert!(
                s.starts_with("timeout:"),
                "expected a `timeout:`-prefixed error, got {s:?}"
            ),
            other => panic!("expected Value::String, got {other:?}"),
        }

        // Peer sends data → read normally, even with the same bound.
        use tokio::io::AsyncWriteExt;
        client.write_all(b"hello").await.unwrap();
        let n = read_once_bounded(
            &mut server,
            &mut buf,
            Some(Duration::from_millis(500)),
            &cancel,
            1,
        )
        .await
        .expect("a peer that sent data must read Ok");
        assert_eq!(&buf[..n], b"hello");

        // Peer closes → EOF is Ok(0), not a timeout error.
        drop(client);
        let n = read_once_bounded(
            &mut server,
            &mut buf,
            Some(Duration::from_millis(500)),
            &cancel,
            1,
        )
        .await
        .expect("EOF must be Ok(0), not an error");
        assert_eq!(n, 0, "EOF reads zero bytes");
    }

    #[test]
    fn test_create_instance_applies_manifest_idle_timeout() {
        // Template built with no timeout — mirrors theater-stage's registration.
        let handler = TcpHandler::new(TcpHandlerConfig::default());
        assert_eq!(handler.shared_state.idle_timeout(), None);

        // A per-actor manifest that sets idle_timeout_secs must take effect on
        // the shared state the read loop reads — the bug this fix closes.
        let cfg = TcpHandlerConfig {
            idle_timeout_secs: Some(42),
            ..Default::default()
        };
        let hc = HandlerConfig::new("tcp", cfg);
        let _inst = handler.create_instance(Some(&hc));
        assert_eq!(
            handler.shared_state.idle_timeout(),
            Some(Duration::from_secs(42))
        );

        // An actor that omits the field must NOT clobber a sibling's value.
        let hc_none = HandlerConfig::new("tcp", TcpHandlerConfig::default());
        let _inst2 = handler.create_instance(Some(&hc_none));
        assert_eq!(
            handler.shared_state.idle_timeout(),
            Some(Duration::from_secs(42)),
            "omitting idle_timeout_secs must not reset an already-configured value"
        );
    }

    #[test]
    fn test_tcp_interface_hash_determinism() {
        let interface1 = tcp_interface();
        let interface2 = tcp_interface();
        assert_eq!(interface1.hash(), interface2.hash());
    }

    #[test]
    fn test_tcp_handler_interface_hashes() {
        let config = TcpHandlerConfig::default();
        let handler = TcpHandler::new(config);

        let hashes = handler.interface_hashes();
        assert_eq!(hashes.len(), 1);
        assert_eq!(hashes[0].0, "theater:simple/tcp");

        // Hash should be non-zero
        assert!(!hashes[0].1.as_bytes().iter().all(|&b| b == 0));
    }

    #[test]
    fn test_connection_state_enum() {
        assert_ne!(ConnectionState::Pending, ConnectionState::Active);
    }

    #[test]
    fn test_data_mode_enum() {
        assert_ne!(DataMode::Passive, DataMode::Active);
        assert_ne!(DataMode::Passive, DataMode::Once);
        assert_ne!(DataMode::Active, DataMode::Once);
    }
}

#[cfg(test)]
mod tls_upgrade_tests {
    use super::*;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
    use std::time::Duration;
    use theater::actor::types::ActorOperation;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    fn tls_pair() -> (tokio_rustls::TlsAcceptor, tokio_rustls::TlsConnector) {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let der = CertificateDer::from(cert.cert.der().to_vec());
        let key = PrivateKeyDer::try_from(cert.key_pair.serialize_der()).unwrap();
        let server = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![der.clone()], key)
            .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(der).unwrap();
        let client = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        (
            tokio_rustls::TlsAcceptor::from(Arc::new(server)),
            tokio_rustls::TlsConnector::from(Arc::new(client)),
        )
    }

    /// An active-mode connection: read half loose, write half in the state.
    async fn active_pair() -> (UnifiedReadHalf, Arc<Mutex<StreamState>>, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (sock, _) = listener.accept().await.unwrap();
        let (r, w) = UnifiedStream::Plain(sock).into_split();
        (r, Arc::new(Mutex::new(StreamState::WriteOnly(w))), client)
    }

    #[tokio::test]
    async fn upgrades_both_directions() {
        let (acceptor, connector) = tls_pair();
        let (read, state, client) = active_pair().await;
        let name = ServerName::try_from("localhost").unwrap();
        let client = tokio::spawn(async move {
            let mut tls = connector.connect(name, client).await.unwrap();
            tls.write_all(b"ping").await.unwrap();
            let mut buf = [0u8; 4];
            tls.read_exact(&mut buf).await.unwrap();
            buf
        });
        let mut read = upgrade_active_to_tls(&state, read, acceptor, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(state.lock().await.is_tls(), Some(true));
        let mut buf = [0u8; 4];
        read.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        if let StreamState::WriteOnly(w) = &mut *state.lock().await {
            w.write_all(b"pong").await.unwrap();
            w.flush().await.unwrap();
        }
        assert_eq!(&client.await.unwrap(), b"pong");
    }

    /// A connection in the shared map as set-active leaves it (active, write
    /// half parked), its read half, and a mock actor that reports the first
    /// on-data's bytes. The TLS client has already connected and written
    /// "hello\n" before any of this, so its ClientHello is waiting in the socket,
    /// as it is for a gate whose client speaks first.
    async fn buffered_hello() -> (
        Arc<SharedTcpState>,
        u64,
        UnifiedReadHalf,
        ActorHandle,
        tokio::sync::oneshot::Receiver<Vec<u8>>,
        tokio_rustls::TlsAcceptor,
    ) {
        let (acceptor, connector) = tls_pair();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let tcp = TcpStream::connect(addr).await.unwrap();
            let name = ServerName::try_from("localhost").unwrap();
            if let Ok(mut tls) = connector.connect(name, tcp).await {
                let _ = tls.write_all(b"hello\n").await;
                let _ = tls.flush().await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        let (sock, peer_addr) = listener.accept().await.unwrap();
        // let the ClientHello arrive before the loop exists
        tokio::time::sleep(Duration::from_millis(100)).await;
        let st = Arc::new(SharedTcpState::new(None, None));
        let conn_id = st.next_id();
        let (read, write) = UnifiedStream::Plain(sock).into_split();
        st.connections.lock().await.insert(
            conn_id,
            ConnectionEntry {
                stream: Arc::new(Mutex::new(StreamState::WriteOnly(write))),
                peer_addr,
                origin: ConnOrigin::Accepted("127.0.0.1:0".into()),
                owner: TheaterId::generate(),
                state: ConnectionState::Active,
                data_mode: DataMode::Active,
                reader: None,
                peer_cert_sha256: None,
            },
        );
        let (op_tx, mut op_rx) = tokio::sync::mpsc::channel::<ActorOperation>(4);
        let (info_tx, _info_rx) = tokio::sync::mpsc::channel(4);
        let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(4);
        let handle = ActorHandle::new(op_tx, info_tx, ctrl_tx);
        let (got_tx, got_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let mut got_tx = Some(got_tx);
            while let Some(ActorOperation::CallFunctionPack {
                name,
                params,
                response_tx,
            }) = op_rx.recv().await
            {
                if name == "theater:simple/tcp-client.on-data" {
                    if let Ok(Value::Tuple(v)) = theater::pack_bridge::decode_value(&params) {
                        // a list<u8> decodes as Bytes; take a List of U8 too
                        let bytes: Option<Vec<u8>> = match v.get(1) {
                            Some(Value::Bytes(b)) => Some(b.clone()),
                            Some(Value::List { items, .. }) => Some(
                                items
                                    .iter()
                                    .filter_map(
                                        |x| if let Value::U8(b) = x { Some(*b) } else { None },
                                    )
                                    .collect(),
                            ),
                            _ => None,
                        };
                        if let (Some(bytes), Some(tx)) = (bytes, got_tx.take()) {
                            let _ = tx.send(bytes);
                        }
                    }
                }
                let _ = response_tx.send(Ok(vec![]));
            }
        });
        (st, conn_id, read, handle, got_rx, acceptor)
    }

    /// set-active's "active-tls" (0270): the upgrade is queued before the loop
    /// starts, so a ClientHello already in the socket goes to the handshake and
    /// the actor's first on-data is the decrypted "hello\n".
    #[tokio::test]
    async fn active_tls_handshakes_before_the_first_read() {
        let (st, conn_id, read, handle, got, acceptor) = buffered_hello().await;
        spawn_read_loop(
            conn_id,
            read,
            handle,
            st.clone(),
            false,
            CancellationToken::new(),
            Some(acceptor),
        )
        .await;
        let first = tokio::time::timeout(Duration::from_secs(5), got)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            first, b"hello\n",
            "the first on-data should be the decrypted hello"
        );
        let stream = st
            .connections
            .lock()
            .await
            .get(&conn_id)
            .map(|e| e.stream.clone())
            .unwrap();
        assert_eq!(stream.lock().await.is_tls(), Some(true));
    }

    /// The race "active-tls" closes: activating, then queuing the upgrade (what
    /// a handler that calls set-active "active" and then upgrade-to-tls-server
    /// does) lets the loop read the waiting ClientHello as plain bytes, a TLS
    /// handshake record (0x16), before the upgrade is there to see.
    #[tokio::test]
    async fn queuing_the_upgrade_after_activating_reads_the_hello_as_plain() {
        let (st, conn_id, read, handle, got, acceptor) = buffered_hello().await;
        spawn_read_loop(
            conn_id,
            read,
            handle,
            st.clone(),
            false,
            CancellationToken::new(),
            None,
        )
        .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        st.tls_upgrades.lock().await.insert(conn_id, acceptor);
        st.tls_upgrades_changed
            .send_modify(|n| *n = n.wrapping_add(1));
        let first = tokio::time::timeout(Duration::from_secs(5), got)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            first.first(),
            Some(&0x16),
            "the ClientHello, read as plain bytes"
        );
    }

    #[tokio::test]
    async fn silent_client_times_out() {
        let (acceptor, _) = tls_pair();
        let (read, state, _client) = active_pair().await;
        let err = upgrade_active_to_tls(&state, read, acceptor, Duration::from_millis(100))
            .await
            .err()
            .unwrap();
        assert!(err.contains("timed out"), "{}", err);
        assert_eq!(state.lock().await.is_tls(), None);
    }

    #[tokio::test]
    async fn plain_bytes_fail_the_handshake() {
        let (acceptor, _) = tls_pair();
        let (read, state, mut client) = active_pair().await;
        client.write_all(b"RSET\r\n").await.unwrap();
        let err = upgrade_active_to_tls(&state, read, acceptor, Duration::from_secs(5))
            .await
            .err()
            .unwrap();
        assert!(err.contains("handshake failed"), "{}", err);
    }
}

#[cfg(test)]
mod child_config_tests {
    use super::*;

    fn spawner_config() -> TcpHandlerConfig {
        TcpHandlerConfig {
            listen: Some("127.0.0.1:8080".into()),
            max_connections: Some(10),
            client_tls: Some(ClientTlsConfig {
                enabled: true,
                ca_cert: Some("/etc/spawner/ca.pem".into()),
                skip_verify: false,
                pin_sha256: None,
                auto_handshake: true,
            }),
            server_tls: Some(ServerTlsConfig {
                enabled: true,
                cert: "/etc/spawner/cert.pem".into(),
                key: "/etc/spawner/key.pem".into(),
                auto_handshake: true,
            }),
            idle_timeout_secs: Some(30),
            ..Default::default()
        }
    }

    #[test]
    fn child_config_cannot_exceed_spawner() {
        let spawner = spawner_config();
        // The spawner's own config, a lower limit, and dropping TLS all pass.
        spawner.check_child(&spawner).unwrap();
        spawner
            .check_child(&TcpHandlerConfig {
                max_connections: Some(2),
                client_tls: None,
                server_tls: None,
                listen: None,
                idle_timeout_secs: None,
                ..Default::default()
            })
            .unwrap();

        let refused = |child: TcpHandlerConfig, key: &str| {
            let e = spawner
                .check_child(&child)
                .expect_err("widening is refused");
            assert!(e.contains(key), "{e}");
        };
        let s = spawner_config;
        refused(
            TcpHandlerConfig {
                max_connections: Some(11),
                ..s()
            },
            "max_connections",
        );
        refused(
            TcpHandlerConfig {
                max_connections: None,
                ..s()
            },
            "max_connections",
        );
        refused(
            TcpHandlerConfig {
                listen: Some("0.0.0.0:80".into()),
                ..s()
            },
            "listen",
        );
        refused(
            TcpHandlerConfig {
                idle_timeout_secs: Some(1),
                ..s()
            },
            "idle_timeout_secs",
        );
        let mut c = s();
        c.client_tls.as_mut().unwrap().ca_cert = Some("/home/other/ca.pem".into());
        refused(c, "client_tls.ca_cert");
        let mut c = s();
        c.client_tls.as_mut().unwrap().skip_verify = true;
        refused(c, "client_tls.skip_verify");
        let mut c = s();
        c.server_tls.as_mut().unwrap().key = "/etc/ssh/ssh_host_ed25519_key".into();
        refused(c, "server_tls");

        // A spawner without TLS: a child may verify with system roots, but
        // may not name a host file.
        let plain = TcpHandlerConfig::default();
        plain
            .check_child(&TcpHandlerConfig {
                client_tls: Some(ClientTlsConfig {
                    enabled: true,
                    ca_cert: None,
                    skip_verify: false,
                    pin_sha256: None,
                    auto_handshake: true,
                }),
                ..Default::default()
            })
            .unwrap();
        let e = plain
            .check_child(&TcpHandlerConfig {
                client_tls: s().client_tls,
                ..Default::default()
            })
            .expect_err("a ca_cert path is refused");
        assert!(e.contains("client_tls.ca_cert"), "{e}");
        let e = plain
            .check_child(&TcpHandlerConfig {
                server_tls: s().server_tls,
                ..Default::default()
            })
            .expect_err("cert and key paths are refused");
        assert!(e.contains("server_tls"), "{e}");
    }

    #[test]
    fn address_allowlists_match_host_and_port() {
        let list = Some(vec![
            "127.0.0.1:8080".to_string(),
            "example.com".to_string(),
            "[::1]:443".to_string(),
        ]);
        let ok = |a: &str| check_address(&list, "connect", a).is_ok();
        assert!(ok("127.0.0.1:8080"));
        assert!(!ok("127.0.0.1:8081"));
        assert!(!ok("127.0.0.10:8080"), "not a prefix match");
        assert!(ok("example.com:443") && ok("EXAMPLE.com:25"));
        assert!(!ok("example.com.evil:443"));
        assert!(ok("[::1]:443"));
        assert!(!ok("[::1]:80"));
        assert!(!ok("127.0.0.1:notaport"));
        assert!(check_address(&None, "listen", "0.0.0.0:1").is_ok());
        let e = check_address(&list, "listen", "0.0.0.0:80").unwrap_err();
        assert_eq!(
            e,
            Value::String("permission denied: listen to 0.0.0.0:80 not allowed".into())
        );
        // Names and addresses are matched as the actor wrote them, never
        // resolved: an address entry does not admit a name for it, and a
        // name entry admits only that name.
        let by_addr = Some(vec!["127.0.0.1:7800".to_string()]);
        assert!(check_address(&by_addr, "connect", "localhost:7800").is_err());
        let by_name = Some(vec!["localhost:7800".to_string()]);
        assert!(check_address(&by_name, "connect", "localhost:7800").is_ok());
        assert!(check_address(&by_name, "connect", "127.0.0.1:7800").is_err());
        assert_eq!(split_host_port("::1"), Some(("::1", None)));
        assert_eq!(split_host_port("[::1]"), Some(("[::1]", None)));
    }

    #[test]
    fn child_address_lists_must_be_within_spawner() {
        let spawner = TcpHandlerConfig {
            allowed_listen: Some(vec!["127.0.0.1".into()]),
            allowed_connect: Some(vec!["db.internal:5432".into()]),
            ..Default::default()
        };
        spawner
            .check_child(&TcpHandlerConfig {
                allowed_listen: Some(vec!["127.0.0.1:9000".into()]),
                allowed_connect: Some(vec![]),
                ..Default::default()
            })
            .expect("narrowing is allowed");
        let refused = |child: TcpHandlerConfig, key: &str| {
            let e = spawner
                .check_child(&child)
                .expect_err("widening is refused");
            assert!(e.contains(key), "{e}");
        };
        let narrow = || TcpHandlerConfig {
            allowed_listen: Some(vec!["127.0.0.1:9000".into()]),
            allowed_connect: Some(vec!["db.internal:5432".into()]),
            ..Default::default()
        };
        refused(
            TcpHandlerConfig {
                allowed_listen: Some(vec!["0.0.0.0:9000".into()]),
                ..narrow()
            },
            "allowed_listen",
        );
        refused(
            TcpHandlerConfig {
                allowed_listen: None,
                ..narrow()
            },
            "allowed_listen",
        );
        refused(
            TcpHandlerConfig {
                allowed_connect: Some(vec!["db.internal".into()]),
                ..narrow()
            },
            "allowed_connect",
        );
        refused(
            TcpHandlerConfig {
                allowed_connect: None,
                ..narrow()
            },
            "allowed_connect",
        );
    }

    #[test]
    fn check_child_config_parses_the_block() {
        let h = TcpHandler::new(TcpHandlerConfig {
            max_connections: Some(1),
            ..Default::default()
        });
        let e = h
            .check_child_config(&HandlerConfig::new(
                "tcp",
                TcpHandlerConfig {
                    max_connections: Some(2),
                    ..Default::default()
                },
            ))
            .expect_err("refused");
        assert!(e.contains("max_connections"), "{e}");
    }

    /// 0289: the backoff doubles from 10 ms to a 1 s cap, logs an episode's first
    /// error and then at most a reminder a minute, and reports the episode's
    /// count when an accept succeeds, starting over after.
    #[test]
    fn accept_backoff_doubles_to_a_cap_and_logs_once_per_episode() {
        let mut b = AcceptBackoff::default();
        let t0 = std::time::Instant::now();
        let mut delays = Vec::new();
        let mut notes = Vec::new();
        for i in 0..10u64 {
            let (d, note) = b.failed(t0 + std::time::Duration::from_millis(i));
            delays.push(d.as_millis());
            notes.push(note);
        }
        assert_eq!(
            delays,
            vec![10, 20, 40, 80, 160, 320, 640, 1000, 1000, 1000]
        );
        assert_eq!(notes[0], AcceptNote::Started);
        assert!(
            notes[1..].iter().all(|n| *n == AcceptNote::Quiet),
            "{notes:?}"
        );
        // a minute on, one reminder, then quiet again
        let later = t0 + ACCEPT_ERROR_NOTE_EVERY + std::time::Duration::from_secs(1);
        assert_eq!(b.failed(later).1, AcceptNote::Ongoing);
        assert_eq!(b.failed(later).1, AcceptNote::Quiet);
        let (errors, _) = b.succeeded(later).expect("an episode was running");
        assert_eq!(errors, 12);
        // a fresh episode starts from the bottom, and a success with none is quiet
        assert!(b.succeeded(later).is_none());
        assert_eq!(b.failed(later), (ACCEPT_BACKOFF_FIRST, AcceptNote::Started));
        // per-connection failures don't back off
        assert!(accept_error_is_per_connection(&std::io::Error::from(
            std::io::ErrorKind::ConnectionAborted
        )));
        assert!(!accept_error_is_per_connection(
            &std::io::Error::from_raw_os_error(libc::EMFILE)
        ));
    }

    /// 0289: out of file descriptors, the accept loop backs off instead of
    /// spinning, and accepts again once descriptors free up. RLIMIT_NOFILE is
    /// the whole process's, so the test re-runs itself alone in a child process
    /// and lowers it there.
    #[test]
    fn accept_loop_backs_off_when_out_of_descriptors() {
        const CHILD: &str = "THEATER_TCP_FD_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // this test's name as the harness filters it: its module path, less the crate
            let module = module_path!().split_once("::").map_or("", |(_, m)| m);
            let name = format!("{module}::accept_loop_backs_off_when_out_of_descriptors");
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([name.as_str(), "--exact", "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout).to_string()
                + &String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "child: {text}");
            assert!(text.contains("1 passed"), "the child ran no test: {text}");
            return;
        }
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let st = Arc::new(SharedTcpState::new(None, None));
            let (op_tx, mut op_rx) = tokio::sync::mpsc::channel::<theater::ActorOperation>(64);
            let (info_tx, _info_rx) = tokio::sync::mpsc::channel(4);
            let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(4);
            let actor_handle = ActorHandle::new(op_tx, info_tx, ctrl_tx);
            let served = Arc::new(AtomicU64::new(0));
            let served_t = served.clone();
            tokio::spawn(async move {
                while let Some(op) = op_rx.recv().await {
                    let theater::ActorOperation::CallFunctionPack { response_tx, .. } = op;
                    served_t.fetch_add(1, Ordering::Relaxed);
                    let _ = response_tx.send(Ok(vec![]));
                }
            });
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            // clients first, while descriptors are free: the kernel completes
            // their handshakes, and they wait in the backlog to be accepted
            let clients: Vec<std::net::TcpStream> = (0..3)
                .map(|_| std::net::TcpStream::connect(addr).unwrap())
                .collect();
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            assert_eq!(
                unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
                0
            );
            let saved = limit;
            // now no new descriptor can be opened: every accept fails, EMFILE
            limit.rlim_cur = 1;
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
            let cancel = CancellationToken::new();
            tokio::spawn(run_accept_loop(
                listener,
                1,
                addr.to_string().into(),
                cancel.clone(),
                Arc::new(None),
                st.clone(),
                TheaterId::generate(),
                actor_handle,
                TLS_HANDSHAKE_TIMEOUT,
            ));
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            let errors = st.accept_errors.load(Ordering::Relaxed);
            // with backoff: 10+20+40+...+640 ms, then 1 s steps, so about 8 tries
            // in 1.5 s; without it, millions
            assert!(
                (1..=20).contains(&errors),
                "{errors} accept errors in 1.5 s"
            );
            assert_eq!(served.load(Ordering::Relaxed), 0);
            // descriptors back: the waiting clients are accepted within a backoff step
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &saved) }, 0);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while served.load(Ordering::Relaxed) < 3 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "accepted {} of 3 after descriptors freed",
                    served.load(Ordering::Relaxed)
                );
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            cancel.cancel();
            drop(clients);
        });
    }
}
