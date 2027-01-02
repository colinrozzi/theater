//! # HTTP Client Handler
//!
//! Provides a single outbound HTTP(S) request primitive (`request`) to
//! WebAssembly actors in the Theater system. Built in the modern packr /
//! Graph-ABI style — it embeds `http-client.pact`, marshals the request /
//! response records to and from packr `Value`s, and makes the call with
//! `reqwest` (rustls, no OpenSSL).
//!
//! ## Permission model
//!
//! Every request is permission-gated. The handler is configured with an
//! `allowed_hosts` allowlist in the actor's manifest:
//!
//! ```toml
//! [[handler]]
//! type = "http-client"
//! allowed_hosts = ["api.example.com", "example.org"]
//! ```
//!
//! A request whose URL host is not in `allowed_hosts` is rejected before any
//! network I/O happens, returning `Err("http-client: host '<h>' not in
//! allowed_hosts")`. An empty allowlist rejects every host.
//!
//! The actor's granted `HttpClientPermissions` (set by the runtime through
//! `set_permissions`) are checked too: its `allowed_hosts` and
//! `allowed_methods`, when set, must also admit the request. Without the
//! capability every request is refused. A spawned actor's `allowed_hosts` must
//! be a subset of its spawner's (`check_child_config`).
//!
//! Redirects are followed only to hosts both lists admit, never from https
//! down to http, and at most `max_redirects` times (the grant's, or 10). A
//! redirect that breaks a rule fails the request; nothing is sent to its target.
//!
//! A response body is read only up to the grant's `max_response_bytes` (or
//! 10 MiB): a longer one fails the request as soon as it passes the cap, so
//! the host never buffers more than that for an actor.
//!
//! A request, redirects and body included, must finish within the grant's
//! `timeout` (ms, or 60 s), so a server that trickles bytes cannot hold it open.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use tracing::{debug, error, info};

use theater::actor::handle::ActorHandle;
use theater::config::actor_manifest::{HandlerConfig, HttpClientHandlerConfig};
use theater::config::enforcement::PermissionChecker;
use theater::config::permissions::{HandlerPermission, HttpClientPermissions};
use theater::handler::{Handler, HandlerContext, SharedActorInstance};
use theater::shutdown::ShutdownReceiver;

use theater::pack_bridge::{
    pact_result_host_fn, parse_pact, InterfaceImpl, TypeHash, Value, ValueType,
};

// ============================================================================
// Interface
// ============================================================================

const HTTP_CLIENT_PACT: &str = include_str!("../http-client.pact");

fn http_client_interface() -> InterfaceImpl {
    let pact = parse_pact(HTTP_CLIENT_PACT).expect("embedded http-client.pact should be valid");
    InterfaceImpl::from_pact(&pact)
}

// ============================================================================
// Handler
// ============================================================================

/// Handler that lets actors make outbound HTTP(S) requests, gated by a
/// per-manifest allowed-hosts allowlist.
#[derive(Clone)]
pub struct HttpClientHandler {
    config: HttpClientHandlerConfig,
    /// The actor's granted capability. Unrestricted until the runtime sets the
    /// actor's grant; `None` refuses every request.
    permissions: Option<HttpClientPermissions>,
}

impl HttpClientHandler {
    pub fn new(config: HttpClientHandlerConfig) -> Self {
        Self {
            config,
            permissions: Some(HttpClientPermissions {
                allowed_methods: None,
                allowed_hosts: None,
                max_redirects: None,
                timeout: None,
                max_response_bytes: None,
            }),
        }
    }
}

/// Redirects followed when the grant sets no `max_redirects` (reqwest's own default).
const DEFAULT_MAX_REDIRECTS: usize = 10;

/// Response-body bytes one request may read when the grant sets no
/// `max_response_bytes`.
const DEFAULT_MAX_RESPONSE_BYTES: u64 = 10 * 1024 * 1024;

/// How long one request may take, in ms, when the grant sets no `timeout`.
const DEFAULT_TIMEOUT_MS: u64 = 60_000;

/// The most response-body bytes a request may read under this grant.
fn response_cap(permissions: &Option<HttpClientPermissions>) -> u64 {
    permissions
        .as_ref()
        .and_then(|p| p.max_response_bytes)
        .unwrap_or(DEFAULT_MAX_RESPONSE_BYTES)
}

/// How long one request may take under this grant, in ms.
fn request_timeout(permissions: &Option<HttpClientPermissions>) -> u64 {
    permissions
        .as_ref()
        .and_then(|p| p.timeout)
        .unwrap_or(DEFAULT_TIMEOUT_MS)
}

/// A rustls client whose redirects are checked hop by hop: each target must be
/// http(s), not a downgrade from https, and on a host `check_host` admits; and
/// whose requests end at the grant's timeout. Built once per actor's handler
/// (in `register_host_functions`), so its connection pool is shared by that
/// actor's requests.
fn build_client(
    allowed_hosts: Arc<Vec<String>>,
    permissions: Arc<Option<HttpClientPermissions>>,
) -> reqwest::Client {
    let max_redirects = permissions
        .as_ref()
        .as_ref()
        .and_then(|p| p.max_redirects)
        .unwrap_or(DEFAULT_MAX_REDIRECTS);
    let timeout = std::time::Duration::from_millis(request_timeout(&permissions));
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > max_redirects {
            return attempt.error(format!(
                "http-client: more than {} redirects",
                max_redirects
            ));
        }
        let url = attempt.url();
        let from_https = attempt.previous().last().map(|u| u.scheme()) == Some("https");
        let refusal = match (url.scheme(), url.host_str()) {
            ("http", _) if from_https => Some(format!(
                "http-client: redirect from https to http ('{}') refused",
                url
            )),
            ("http" | "https", Some(host)) => check_host(&allowed_hosts, &permissions, host)
                .err()
                .map(|e| format!("{} (redirect to '{}')", e, url)),
            _ => Some(format!("http-client: redirect to '{}' refused", url)),
        };
        match refusal {
            Some(e) => attempt.error(e),
            None => attempt.follow(),
        }
    });
    reqwest::Client::builder()
        .use_rustls_tls()
        .redirect(policy)
        .timeout(timeout)
        .build()
        .unwrap_or_else(|e| {
            // Never fall back to a client with reqwest's default redirect policy.
            error!("http-client: failed to build rustls client: {e}; redirects disabled");
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(timeout)
                .build()
                .expect("a client with no redirects")
        })
}

/// The refusal for an actor without the http_client capability.
const NOT_GRANTED: &str =
    "http-client: permission denied: http-client capability not granted (permission_policy.http_client)";

/// The request's host must be in the config's allowlist and, when the grant
/// lists hosts or methods, in those too.
fn check_request(
    allowed_hosts: &[String],
    permissions: &Option<HttpClientPermissions>,
    method: &str,
    host: &str,
) -> Result<(), String> {
    if permissions.is_none() {
        return Err(NOT_GRANTED.to_string());
    }
    if !allowed_hosts.iter().any(|h| h == host) {
        return Err(format!("http-client: host '{}' not in allowed_hosts", host));
    }
    PermissionChecker::check_http_operation(permissions, &method.to_uppercase(), host)
        .map_err(|e| format!("http-client: {}", e))
}

/// A redirect target's host must pass the same lists. Its method is not
/// checked: a redirect keeps the request's method or turns it into GET.
fn check_host(
    allowed_hosts: &[String],
    permissions: &Option<HttpClientPermissions>,
    host: &str,
) -> Result<(), String> {
    if !allowed_hosts.iter().any(|h| h == host) {
        return Err(format!("http-client: host '{}' not in allowed_hosts", host));
    }
    let Some(perms) = permissions else {
        return Err(NOT_GRANTED.to_string());
    };
    match &perms.allowed_hosts {
        Some(granted) if !granted.iter().any(|h| h == host) => Err(format!(
            "http-client: host '{}' not in the granted allowed_hosts {:?}",
            host, granted
        )),
        _ => Ok(()),
    }
}

impl Handler for HttpClientHandler {
    fn create_instance(&self, config: Option<&HandlerConfig>) -> Box<dyn Handler> {
        let cfg = match config {
            Some(c) => c.parse::<HttpClientHandlerConfig>().unwrap_or_else(|e| {
                tracing::warn!("invalid http-client handler config: {}; using default", e);
                self.config.clone()
            }),
            None => self.config.clone(),
        };
        let mut handler = HttpClientHandler::new(cfg);
        handler.permissions = self.permissions.clone();
        Box::new(handler)
    }

    fn set_permissions(&mut self, permissions: Option<&HandlerPermission>) {
        self.permissions = permissions.and_then(|p| p.http_client.clone());
    }

    fn check_child_config(&self, config: &HandlerConfig) -> Result<(), String> {
        let child = config
            .parse::<HttpClientHandlerConfig>()
            .map_err(|e| format!("invalid config: {}", e))?;
        match child
            .allowed_hosts
            .iter()
            .find(|h| !self.config.allowed_hosts.contains(h))
        {
            Some(h) => Err(format!(
                "allowed_hosts entry '{}' is not in the spawner's allowed_hosts {:?}",
                h, self.config.allowed_hosts
            )),
            None => Ok(()),
        }
    }

    fn name(&self) -> &str {
        "http-client"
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
        // Import-only handler: the guest imports theater:simple/http-client and
        // calls request(); there is no guest-exported callback interface.
        None
    }

    fn interface_hashes(&self) -> Vec<(String, TypeHash)> {
        self.interfaces()
            .iter()
            .map(|i| (i.name().to_string(), i.hash()))
            .collect()
    }

    fn interfaces(&self) -> Vec<InterfaceImpl> {
        vec![http_client_interface()]
    }

    fn setup(
        &mut self,
        _actor_handle: ActorHandle,
        _actor_instance: SharedActorInstance,
        shutdown_receiver: ShutdownReceiver,
        _event_rx: theater::handler::HandlerEventReceiver,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> {
        info!("HTTP client handler setup (passive)");
        Box::pin(async move {
            shutdown_receiver.wait_for_shutdown().await;
            info!("HTTP client handler shutting down");
            Ok(())
        })
    }

    fn register_host_functions(
        &mut self,
        imports: &mut theater::pack_bridge::HostImports,
        ctx: &mut HandlerContext,
    ) -> anyhow::Result<()> {
        info!("Setting up HTTP client host functions");

        if ctx.is_satisfied("theater:simple/http-client") {
            info!("theater:simple/http-client already satisfied, skipping");
            return Ok(());
        }

        let allowed_hosts = Arc::new(self.config.allowed_hosts.clone());
        let permissions = Arc::new(self.permissions.clone());
        let client = build_client(allowed_hosts.clone(), permissions.clone());
        let max_body = response_cap(&permissions);

        // request(req: http-request) -> result<http-response, string>
        imports.define(
            "theater:simple/http-client",
            "request",
            pact_result_host_fn(move |input: Value| {
                let client = client.clone();
                let allowed = allowed_hosts.clone();
                let permissions = permissions.clone();
                async move {
                    let parts = parse_http_request(&input)?;

                    // Permission check: the URL host must be allowlisted.
                    let url = reqwest::Url::parse(&parts.url).map_err(|e| {
                        Value::String(format!("http-client: invalid url '{}': {}", parts.url, e))
                    })?;
                    let host = url.host_str().ok_or_else(|| {
                        Value::String(format!("http-client: url '{}' has no host", parts.url))
                    })?;
                    check_request(&allowed, &permissions, &parts.method, host)
                        .map_err(Value::String)?;

                    debug!("http-client: {} {}", parts.method, parts.url);
                    do_request(&client, parts, max_body).await
                }
            }),
        );

        ctx.mark_satisfied("theater:simple/http-client");
        Ok(())
    }
}

// ============================================================================
// Request parsing (Value -> parts)
// ============================================================================

struct HttpRequestParts {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
}

/// Parse the incoming `http-request` record `Value` into owned parts. Records
/// marshal as `Value::Record { fields }`; a `Value::Tuple` (positional
/// method/url/headers/body) is accepted defensively.
fn parse_http_request(input: &Value) -> Result<HttpRequestParts, Value> {
    let mut parts = HttpRequestParts {
        method: String::new(),
        url: String::new(),
        headers: Vec::new(),
        body: None,
    };

    match input {
        Value::Record { fields, .. } => {
            for (key, val) in fields {
                match (key.as_str(), val) {
                    ("method", Value::String(s)) => parts.method = s.clone(),
                    ("url", Value::String(s)) => parts.url = s.clone(),
                    ("headers", v) => parts.headers = parse_headers(v),
                    ("body", v) => parts.body = parse_body(v),
                    _ => {}
                }
            }
        }
        Value::Tuple(items) if items.len() >= 2 => {
            if let Value::String(s) = &items[0] {
                parts.method = s.clone();
            }
            if let Value::String(s) = &items[1] {
                parts.url = s.clone();
            }
            if let Some(v) = items.get(2) {
                parts.headers = parse_headers(v);
            }
            if let Some(v) = items.get(3) {
                parts.body = parse_body(v);
            }
        }
        _ => {
            return Err(Value::String(
                "http-client: expected http-request record".to_string(),
            ))
        }
    }

    if parts.method.is_empty() {
        return Err(Value::String(
            "http-client: http-request.method is required".to_string(),
        ));
    }
    if parts.url.is_empty() {
        return Err(Value::String(
            "http-client: http-request.url is required".to_string(),
        ));
    }
    Ok(parts)
}

/// Parse a `list<http-header>` `Value` into name/value pairs. Each entry is an
/// `http-header` record; a `(string, string)` tuple is accepted defensively.
fn parse_headers(v: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Value::List { items, .. } = v {
        for item in items {
            match item {
                Value::Record { fields, .. } => {
                    let mut name = String::new();
                    let mut value = String::new();
                    for (key, val) in fields {
                        match (key.as_str(), val) {
                            ("name", Value::String(s)) => name = s.clone(),
                            ("value", Value::String(s)) => value = s.clone(),
                            _ => {}
                        }
                    }
                    out.push((name, value));
                }
                Value::Tuple(t) if t.len() >= 2 => {
                    if let (Value::String(n), Value::String(val)) = (&t[0], &t[1]) {
                        out.push((n.clone(), val.clone()));
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// Parse an `option<list<u8>>` body `Value`. A bare `list<u8>` is accepted
/// defensively as a present body.
fn parse_body(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Option {
            value: Some(inner), ..
        } => bytes_from_list(inner),
        Value::Option { value: None, .. } => None,
        Value::List { .. } => bytes_from_list(v),
        _ => None,
    }
}

fn bytes_from_list(v: &Value) -> Option<Vec<u8>> {
    if let Value::Bytes(b) = v {
        return Some(b.clone());
    }
    if let Value::List { items, .. } = v {
        Some(
            items
                .iter()
                .filter_map(|x| if let Value::U8(b) = x { Some(*b) } else { None })
                .collect(),
        )
    } else {
        None
    }
}

// ============================================================================
// The request itself (parts -> Value)
// ============================================================================

/// An error and its sources, so a refused redirect says why
/// (reqwest's own message is only "error following redirect").
fn error_chain(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        out.push_str(": ");
        out.push_str(&s.to_string());
        source = s.source();
    }
    out
}

async fn do_request(
    client: &reqwest::Client,
    parts: HttpRequestParts,
    max_body: u64,
) -> Result<Value, Value> {
    let method = reqwest::Method::from_bytes(parts.method.as_bytes()).map_err(|e| {
        Value::String(format!(
            "http-client: invalid method '{}': {}",
            parts.method, e
        ))
    })?;

    let mut req = client.request(method, parts.url);
    for (name, value) in &parts.headers {
        let header_name =
            reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|e| {
                Value::String(format!(
                    "http-client: invalid header name '{}': {}",
                    name, e
                ))
            })?;
        let header_value = reqwest::header::HeaderValue::from_str(value).map_err(|e| {
            Value::String(format!(
                "http-client: invalid header value for '{}': {}",
                name, e
            ))
        })?;
        req = req.header(header_name, header_value);
    }
    if let Some(body) = parts.body {
        req = req.body(body);
    }

    let mut resp = req
        .send()
        .await
        .map_err(|e| Value::String(format!("http-client: request failed: {}", error_chain(&e))))?;

    let status = resp.status().as_u16();

    let headers: Vec<Value> = resp
        .headers()
        .iter()
        .map(|(name, value)| Value::Record {
            type_name: "http-header".to_string(),
            fields: vec![
                ("name".to_string(), Value::String(name.as_str().to_string())),
                (
                    "value".to_string(),
                    Value::String(String::from_utf8_lossy(value.as_bytes()).into_owned()),
                ),
            ],
        })
        .collect();

    // Read chunk by chunk, so a body past the cap is dropped before it is
    // all in memory.
    let too_big = || {
        Value::String(format!(
            "http-client: response body larger than max_response_bytes ({})",
            max_body
        ))
    };
    if resp.content_length().is_some_and(|n| n > max_body) {
        return Err(too_big());
    }
    let mut body_bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        Value::String(format!(
            "http-client: reading response body failed: {}",
            error_chain(&e)
        ))
    })? {
        if (body_bytes.len() + chunk.len()) as u64 > max_body {
            return Err(too_big());
        }
        body_bytes.extend_from_slice(&chunk);
    }

    // One buffer, not a `Value` a byte: the same on the wire.
    let body = Value::Option {
        inner_type: ValueType::List(Box::new(ValueType::U8)),
        value: Some(Box::new(Value::Bytes(body_bytes))),
    };

    Ok(Value::Record {
        type_name: "http-response".to_string(),
        fields: vec![
            ("status".to_string(), Value::U16(status)),
            (
                "headers".to_string(),
                Value::List {
                    elem_type: ValueType::Record("http-header".to_string()),
                    items: headers,
                },
            ),
            ("body".to_string(), body),
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handler(hosts: &[&str]) -> HttpClientHandler {
        HttpClientHandler::new(HttpClientHandlerConfig {
            allowed_hosts: hosts.iter().map(|h| h.to_string()).collect(),
        })
    }

    fn child(hosts: &[&str]) -> HandlerConfig {
        HandlerConfig::new("http-client", handler(hosts).config)
    }

    #[test]
    fn child_hosts_must_be_spawner_hosts() {
        let parent = handler(&["a.example", "b.example"]);
        assert!(parent.check_child_config(&child(&["a.example"])).is_ok());
        assert!(parent.check_child_config(&child(&[])).is_ok());
        let err = parent
            .check_child_config(&child(&["a.example", "evil.example"]))
            .unwrap_err();
        assert!(
            err.contains("allowed_hosts entry 'evil.example'"),
            "{}",
            err
        );
    }

    #[test]
    fn granted_permissions_are_checked() {
        let hosts = vec!["a.example".to_string(), "b.example".to_string()];
        let mut h = handler(&["a.example", "b.example"]);
        assert!(check_request(&hosts, &h.permissions, "GET", "b.example").is_ok());

        // The grant narrows the config's list.
        let mut grant = HandlerPermission::root();
        grant.http_client = Some(HttpClientPermissions {
            allowed_methods: Some(vec!["GET".to_string()]),
            allowed_hosts: Some(vec!["a.example".to_string()]),
            max_redirects: None,
            timeout: None,
            max_response_bytes: None,
        });
        h.set_permissions(Some(&grant));
        assert!(check_request(&hosts, &h.permissions, "get", "a.example").is_ok());
        assert!(check_request(&hosts, &h.permissions, "GET", "b.example").is_err());
        assert!(check_request(&hosts, &h.permissions, "POST", "a.example").is_err());
        // Not in the config's list: refused whatever the grant says.
        assert!(check_request(&hosts, &h.permissions, "GET", "c.example").is_err());

        // No capability: nothing.
        h.set_permissions(Some(&HandlerPermission::default()));
        assert!(check_request(&hosts, &h.permissions, "GET", "a.example").is_err());
        h.set_permissions(None);
        assert!(check_request(&hosts, &h.permissions, "GET", "a.example").is_err());
    }

    /// A one-shot-per-connection HTTP server on 127.0.0.1: `/go` answers 302
    /// to `location` (with `{port}` replaced), anything else 200 "landed".
    /// Returns the port and a count of requests that reached `/landed`.
    async fn redirect_server(location: &'static str) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let landed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = landed.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let resp = if req.starts_with("GET /go ") {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        location.replace("{port}", &port.to_string())
                    )
                } else {
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nlanded"
                        .to_string()
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (port, landed)
    }

    /// A body as large as the default limit arrives whole, in one buffer: a
    /// `Value` a byte took most of a gigabyte for it.
    #[tokio::test]
    async fn a_10_mib_body_is_one_buffer() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let sent: Vec<u8> = (0..DEFAULT_MAX_RESPONSE_BYTES)
            .map(|i| (i % 251) as u8)
            .collect();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let serving = sent.clone();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = sock.read(&mut vec![0u8; 4096]).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                serving.len()
            );
            sock.write_all(head.as_bytes()).await.unwrap();
            sock.write_all(&serving).await.unwrap();
        });
        let answer = get(&["127.0.0.1"], open_grant(), port).await.unwrap();
        let Value::Record { fields, .. } = answer else {
            panic!("not a record")
        };
        let body = fields.into_iter().find(|(k, _)| k == "body").unwrap().1;
        let Value::Option {
            value: Some(body), ..
        } = body
        else {
            panic!("no body")
        };
        assert!(
            matches!(*body, Value::Bytes(got) if got == sent),
            "not the bytes, in one buffer"
        );
    }

    async fn get(
        hosts: &[&str],
        grant: Option<HttpClientPermissions>,
        port: u16,
    ) -> Result<Value, Value> {
        let allowed = Arc::new(hosts.iter().map(|h| h.to_string()).collect::<Vec<_>>());
        let client = build_client(allowed, Arc::new(grant));
        let parts = HttpRequestParts {
            method: "GET".to_string(),
            url: format!("http://127.0.0.1:{}/go", port),
            headers: Vec::new(),
            body: None,
        };
        do_request(&client, parts, DEFAULT_MAX_RESPONSE_BYTES).await
    }

    fn open_grant() -> Option<HttpClientPermissions> {
        Some(HttpClientPermissions {
            allowed_methods: None,
            allowed_hosts: None,
            max_redirects: None,
            timeout: None,
            max_response_bytes: None,
        })
    }

    fn status(v: &Value) -> u16 {
        match v {
            Value::Record { fields, .. } => match fields.iter().find(|(k, _)| k == "status") {
                Some((_, Value::U16(s))) => *s,
                other => panic!("no status: {:?}", other),
            },
            other => panic!("not a record: {:?}", other),
        }
    }

    fn refused(r: Result<Value, Value>) -> String {
        match r {
            Err(Value::String(e)) => e,
            other => panic!("expected a refusal, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn redirect_to_allowed_host_is_followed() {
        let (port, landed) = redirect_server("http://127.0.0.1:{port}/landed").await;
        let v = get(&["127.0.0.1"], open_grant(), port).await.unwrap();
        assert_eq!(status(&v), 200);
        assert_eq!(landed.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn redirect_to_unlisted_host_fails() {
        // localhost is the same server, but not on the list: never reached.
        let (port, landed) = redirect_server("http://localhost:{port}/landed").await;
        let e = refused(get(&["127.0.0.1"], open_grant(), port).await);
        assert!(e.contains("host 'localhost' not in allowed_hosts"), "{}", e);
        assert_eq!(landed.load(std::sync::atomic::Ordering::SeqCst), 0);

        // On the config's list but not the grant's: refused too.
        let grant = Some(HttpClientPermissions {
            allowed_hosts: Some(vec!["127.0.0.1".to_string()]),
            ..open_grant().unwrap()
        });
        let e = refused(get(&["127.0.0.1", "localhost"], grant, port).await);
        assert!(e.contains("not in the granted allowed_hosts"), "{}", e);
        assert_eq!(landed.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Both lists admit it: followed.
        let v = get(&["127.0.0.1", "localhost"], open_grant(), port)
            .await
            .unwrap();
        assert_eq!(status(&v), 200);
        assert_eq!(landed.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn redirect_to_other_scheme_is_not_followed() {
        // reqwest hands a non-http(s) Location back as the 302 itself.
        let (port, _) = redirect_server("file:///etc/passwd").await;
        let v = get(&["127.0.0.1"], open_grant(), port).await.unwrap();
        assert_eq!(status(&v), 302);
    }

    #[tokio::test]
    async fn max_redirects_is_kept() {
        // /go redirects to itself forever.
        let (port, _) = redirect_server("http://127.0.0.1:{port}/go").await;
        let grant = Some(HttpClientPermissions {
            max_redirects: Some(2),
            ..open_grant().unwrap()
        });
        let e = refused(get(&["127.0.0.1"], grant, port).await);
        assert!(e.contains("more than 2 redirects"), "{}", e);
        let e = refused(get(&["127.0.0.1"], open_grant(), port).await);
        assert!(e.contains("more than 10 redirects"), "{}", e);
    }

    /// A server whose every answer is a `len`-byte body, with a
    /// Content-Length or (`chunked`) without one.
    async fn body_server(len: usize, chunked: bool) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = vec![b'x'; len];
                let resp = if chunked {
                    let mut r = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
                    for c in body.chunks(1000) {
                        r.extend_from_slice(format!("{:x}\r\n", c.len()).as_bytes());
                        r.extend_from_slice(c);
                        r.extend_from_slice(b"\r\n");
                    }
                    r.extend_from_slice(b"0\r\n\r\n");
                    r
                } else {
                    let mut r = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        len
                    )
                    .into_bytes();
                    r.extend_from_slice(&body);
                    r
                };
                let _ = sock.write_all(&resp).await;
            }
        });
        port
    }

    async fn get_body(port: u16, max_body: u64) -> Result<Value, Value> {
        let client = build_client(
            Arc::new(vec!["127.0.0.1".to_string()]),
            Arc::new(open_grant()),
        );
        let parts = HttpRequestParts {
            method: "GET".to_string(),
            url: format!("http://127.0.0.1:{}/", port),
            headers: Vec::new(),
            body: None,
        };
        do_request(&client, parts, max_body).await
    }

    #[tokio::test]
    async fn response_body_is_capped() {
        for chunked in [false, true] {
            let port = body_server(5000, chunked).await;
            // At the cap: read whole.
            let v = get_body(port, 5000).await.unwrap();
            assert_eq!(status(&v), 200);
            // One byte under: refused, whether or not the length was sent ahead.
            let e = refused(get_body(port, 4999).await);
            assert!(
                e.contains("response body larger than max_response_bytes (4999)"),
                "chunked {}: {}",
                chunked,
                e
            );
        }
    }

    #[tokio::test]
    async fn a_stalled_body_times_out() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // Promises 100 bytes, sends 10, then holds the connection open.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n0123456789")
                .await;
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            drop(sock);
        });
        let grant = Some(HttpClientPermissions {
            timeout: Some(200),
            ..open_grant().unwrap()
        });
        let client = build_client(Arc::new(vec!["127.0.0.1".to_string()]), Arc::new(grant));
        let parts = HttpRequestParts {
            method: "GET".to_string(),
            url: format!("http://127.0.0.1:{}/", port),
            headers: Vec::new(),
            body: None,
        };
        let started = std::time::Instant::now();
        let e = refused(do_request(&client, parts, DEFAULT_MAX_RESPONSE_BYTES).await);
        assert!(e.contains("timed out"), "{}", e);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn timeout_comes_from_the_grant() {
        assert_eq!(request_timeout(&open_grant()), DEFAULT_TIMEOUT_MS);
        let grant = Some(HttpClientPermissions {
            timeout: Some(1500),
            ..open_grant().unwrap()
        });
        assert_eq!(request_timeout(&grant), 1500);
    }

    #[test]
    fn response_cap_comes_from_the_grant() {
        assert_eq!(response_cap(&open_grant()), DEFAULT_MAX_RESPONSE_BYTES);
        let grant = Some(HttpClientPermissions {
            max_response_bytes: Some(1024),
            ..open_grant().unwrap()
        });
        assert_eq!(response_cap(&grant), 1024);
    }

    #[test]
    fn redirect_host_needs_a_capability() {
        let hosts = vec!["a.example".to_string()];
        assert!(check_host(&hosts, &open_grant(), "a.example").is_ok());
        assert!(check_host(&hosts, &None, "a.example").is_err());
    }
}
