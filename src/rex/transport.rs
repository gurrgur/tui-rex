use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use rexrs::{AsyncRexClient, AsyncTransport, ClientKind, Frame as ControlWsFrame};
use serde::Deserialize;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::oneshot,
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};

pub const MIN_API_REVISION: u32 = 8;
pub const MAX_API_REVISION: u32 = 37;
pub const CONTROL_PROTOCOL: &str = "rex.control.v1";

pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

pub type Socket = WebSocketStream<tokio_tungstenite::MaybeTlsStream<Box<dyn Io>>>;
pub type ControlClient = AsyncRexClient<DetachedTransport>;

/// Normalize an endpoint string from `hosts.list` (`unix://`, `/path`, `ws://`, `wss://`,
/// `http://`, `https://`, or bare Tailscale/DNS hostname like `studio.tail1234.ts.net`) into a
/// connectable endpoint string for `open_socket`. Returns `None` for unsupported schemes (e.g.
/// bare `ssh://` until an SSH tunnel is forwarded).
pub fn normalize_host_endpoint(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if s.starts_with("unix://") {
        let path = s.strip_prefix("unix://").unwrap_or("");
        return Path::new(path).exists().then(|| s.to_owned());
    }
    if s.starts_with('/') {
        return Path::new(s).exists().then(|| format!("unix://{s}"));
    }
    if s.starts_with("ws://")
        || s.starts_with("wss://")
        || s.starts_with("http://")
        || s.starts_with("https://")
    {
        return Some(s.to_owned());
    }
    if s.contains("://") {
        return None;
    }
    // Bare hostname or host:port (e.g., Tailscale MagicDNS / HTTPS Rex server).
    Some(format!("wss://{s}"))
}

/// Whether the server refused this client (HTTP 401/403, or a close/RPC error saying so) rather
/// than being unreachable. Matches typed errors: message text can contain ports or paths.
pub fn is_access_denied(err: &anyhow::Error) -> bool {
    use tokio_tungstenite::tungstenite::Error as WsError;
    err.chain().any(|cause| {
        if let Some(WsError::Http(resp)) = cause.downcast_ref::<WsError>() {
            return matches!(resp.status().as_u16(), 401 | 403);
        }
        match cause.downcast_ref::<rexrs::Error>() {
            Some(rexrs::Error::Api(e)) => matches!(e.status(), 401 | 403),
            Some(rexrs::Error::Closed { reason, .. }) => {
                let reason = reason.to_ascii_lowercase();
                ["pair", "authenticat", "unauthorized", "forbidden", "denied"]
                    .iter()
                    .any(|w| reason.contains(w))
            }
            _ => false,
        }
    })
}

/// Resolve the Rex endpoint from CLI override, config default, `REX_SERVER`, or default local Unix socket.
pub fn resolve_endpoint(explicit: Option<&str>, config_default: &str) -> Result<String> {
    let explicit = explicit.map(str::trim).filter(|s| !s.is_empty());
    match explicit.unwrap_or(config_default.trim()) {
        "" | "local" => default_local_endpoint(),
        raw if explicit.is_some() => parse_endpoint(raw),
        raw => parse_endpoint(raw).context("invalid connection.default_server"),
    }
}

pub fn default_local_endpoint() -> Result<String> {
    match std::env::var("REX_SERVER") {
        Ok(env) if !env.trim().is_empty() => {
            parse_endpoint(env.trim()).context("invalid REX_SERVER")
        }
        _ => Ok(format!("unix://{}", default_socket_path().display())),
    }
}

/// Validate a user-supplied address and normalize it to what `open_socket` accepts:
/// `unix://<raw path>` or a `ws(s)://` / `http(s)://` URL. Also takes the other forms Rex itself
/// prints: a bare socket path, a percent-encoded `unix://` path, and `tcp://host:port`.
pub fn parse_endpoint(raw: &str) -> Result<String> {
    let expected = "expected unix:///path, ws://host:port, wss://host, or \"local\"";
    if raw.starts_with("unix://") || raw.starts_with('/') {
        return match rexrs::Endpoint::parse(raw) {
            Ok(rexrs::Endpoint::Unix(path)) => Ok(format!("unix://{}", path.display())),
            _ => bail!("invalid Rex server address `{raw}` ({expected})"),
        };
    }
    let address = match raw.strip_prefix("tcp://") {
        Some(rest) => format!("ws://{rest}"),
        None => raw.to_owned(),
    };
    let valid = url::Url::parse(&address).is_ok_and(|url| {
        matches!(url.scheme(), "ws" | "wss" | "http" | "https") && url.host_str().is_some()
    });
    if !valid {
        bail!("invalid Rex server address `{raw}` ({expected})");
    }
    Ok(address)
}

pub fn default_socket_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        home.join("Library/Application Support/rex/server.sock")
    }
    #[cfg(not(target_os = "macos"))]
    {
        let uid = unsafe { libc::geteuid() };
        resolve_unix_socket_path(
            std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
            std::env::var_os("XDG_STATE_HOME").map(PathBuf::from),
            std::env::var_os("HOME").map(PathBuf::from),
            uid,
        )
    }
}

#[cfg(not(target_os = "macos"))]
fn resolve_unix_socket_path(
    xdg_runtime_dir: Option<PathBuf>,
    xdg_state_home: Option<PathBuf>,
    home: Option<PathBuf>,
    uid: u32,
) -> PathBuf {
    let runtime = xdg_runtime_dir
        .filter(|p| !p.as_os_str().is_empty())
        .map(|d| d.join("rex/server.sock"));
    let state = xdg_state_home
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| {
            home.filter(|p| !p.as_os_str().is_empty())
                .map(|h| h.join(".local/state"))
        })
        .map(|d| d.join("rex/run/server.sock"));
    let candidates: Vec<PathBuf> = runtime.into_iter().chain(state).collect();

    if let Some(existing) = candidates.iter().find(|p| p.exists()) {
        return existing.clone();
    }
    candidates
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}/rex/server.sock")))
}

/// If `endpoint` points to a local Unix socket that does not yet exist and `autostart` is enabled,
/// invoke `rex server start` and wait briefly for the socket to appear.
pub async fn ensure_local_server(endpoint: &str, autostart: bool) -> Result<()> {
    let Some(sock) = endpoint.strip_prefix("unix://") else {
        return Ok(());
    };
    let path = Path::new(sock);
    if tokio::net::UnixStream::connect(path).await.is_ok() {
        return Ok(());
    }
    if !autostart {
        bail!(
            "Rex server is not listening at {} (autostart disabled)",
            path.display()
        );
    }
    let status = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::process::Command::new("rex")
            .args(["server", "start"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status(),
    )
    .await
    .context("timed out running `rex server start`")?
    .context("failed to spawn `rex server start` (is `rex` on PATH?)")?;

    if !status.success() {
        bail!("`rex server start` exited with status {status}");
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if tokio::net::UnixStream::connect(path).await.is_ok() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "Rex server started but socket {} did not become reachable",
                path.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn open_io(endpoint: &str, url: &url::Url) -> Result<Box<dyn Io>> {
    if let Some(path) = endpoint.strip_prefix("unix://") {
        let stream = tokio::net::UnixStream::connect(Path::new(path))
            .await
            .with_context(|| format!("failed to connect to Rex Unix socket {path}"))?;
        return Ok(Box::new(stream));
    }
    // `TcpStream::connect` takes IPv6 addresses without the URL's brackets.
    let host = url
        .host_str()
        .context("Rex endpoint needs a host")?
        .trim_matches(['[', ']']);
    let port = url
        .port_or_known_default()
        .context("Rex endpoint needs a port")?;
    let tcp = tokio::net::TcpStream::connect((host, port))
        .await
        .with_context(|| format!("failed to connect to Rex TCP endpoint {host}:{port}"))?;
    tcp.set_nodelay(true)?;
    configure_keepalive(&tcp);
    Ok(Box::new(tcp))
}

fn configure_keepalive(tcp: &tokio::net::TcpStream) {
    let sock = socket2::SockRef::from(tcp);
    let _ = sock.set_tcp_keepalive(
        &socket2::TcpKeepalive::new()
            .with_time(Duration::from_secs(15))
            .with_interval(Duration::from_secs(5))
            .with_retries(3),
    );
    #[cfg(target_os = "linux")]
    let _ = sock.set_tcp_user_timeout(Some(Duration::from_secs(30)));
}

pub async fn open_socket(
    endpoint: &str,
    path: &str,
    protocol: &str,
    config: Option<WebSocketConfig>,
) -> Result<Socket> {
    tokio::time::timeout(
        Duration::from_secs(10),
        open_socket_inner(endpoint, path, protocol, config),
    )
    .await
    .context("Rex WebSocket connection timed out")?
}

async fn open_socket_inner(
    endpoint: &str,
    path: &str,
    protocol: &str,
    config: Option<WebSocketConfig>,
) -> Result<Socket> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut request_url = if endpoint.starts_with("unix://") {
        url::Url::parse("ws://localhost")?
    } else {
        let mut url = url::Url::parse(endpoint)
            .with_context(|| format!("invalid Rex endpoint URL `{endpoint}`"))?;
        let scheme = match url.scheme() {
            "https" | "wss" => "wss",
            "http" | "ws" => "ws",
            other => bail!("unsupported Rex endpoint scheme `{other}`"),
        };
        url.set_scheme(scheme)
            .map_err(|_| anyhow::anyhow!("failed to set WebSocket scheme"))?;
        url
    };
    request_url.set_path(path);
    request_url.set_query(None);

    let mut request = request_url.as_str().into_client_request()?;
    request
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", protocol.parse()?);

    let io = open_io(endpoint, &request_url).await?;
    let (socket, response) =
        tokio_tungstenite::client_async_tls_with_config(request, io, config, None)
            .await
            .context("WebSocket handshake with Rex failed")?;
    let agreed = response
        .headers()
        .get("Sec-WebSocket-Protocol")
        .and_then(|v| v.to_str().ok());
    if agreed != Some(protocol) {
        bail!("Rex did not agree to WebSocket subprotocol `{protocol}` (got {agreed:?})");
    }
    Ok(socket)
}

/// Control transport wrapping a Rex WebSocket with support for detached fire-and-forward requests
/// (used by the pipelined `client.key` queue so slow Lua handlers never stall the control loop).
pub struct DetachedTransport {
    socket: Socket,
    detached: HashMap<String, oneshot::Sender<String>>,
    next_detached: u64,
    pub max_message_bytes: usize,
}

impl DetachedTransport {
    /// Send a JSON-RPC request without blocking on its response; the response is delivered on the
    /// returned oneshot whenever any reader polls the transport. Dropping the receiver discards it.
    pub async fn detach(
        &mut self,
        method: &str,
        payload: impl serde::Serialize,
    ) -> rexrs::Result<oneshot::Receiver<String>> {
        self.next_detached += 1;
        let id = format!("tui-rex-detached:{}", self.next_detached);
        let text = serde_json::to_string(&serde_json::json!({
            "type": "request",
            "id": id,
            "method": method,
            "payload": payload,
        }))?;
        if self.max_message_bytes > 0 && text.len() > self.max_message_bytes {
            return Err(rexrs::Error::RequestTooLarge {
                size: text.len(),
                limit: self.max_message_bytes,
            });
        }
        let (tx, rx) = oneshot::channel();
        self.detached.retain(|_, reply| !reply.is_closed());
        self.detached.insert(id, tx);
        <Self as AsyncTransport>::send(self, text).await?;
        Ok(rx)
    }
}

#[derive(Deserialize)]
struct ControlPeek {
    #[serde(rename = "type")]
    kind: String,
    id: Option<String>,
}

impl AsyncTransport for DetachedTransport {
    async fn send(&mut self, text: String) -> rexrs::Result<()> {
        self.socket
            .send(Message::Text(text.into()))
            .await
            .map_err(rexrs::Error::transport)
    }

    async fn recv(&mut self) -> rexrs::Result<ControlWsFrame> {
        loop {
            match self.socket.next().await {
                Some(Ok(Message::Text(text))) => {
                    let s = text.to_string();
                    if let Ok(peek) = serde_json::from_str::<ControlPeek>(&s)
                        && peek.kind == "response"
                        && let Some(id) = peek.id
                        && let Some(reply) = self.detached.remove(&id)
                    {
                        let _ = reply.send(s);
                        continue;
                    }
                    return Ok(ControlWsFrame::Text(s));
                }
                Some(Ok(Message::Close(frame))) => {
                    return Ok(ControlWsFrame::Closed {
                        code: frame.as_ref().map(|f| f.code.into()),
                        reason: frame.map(|f| f.reason.to_string()).unwrap_or_default(),
                    });
                }
                Some(Ok(Message::Ping(payload))) => {
                    let _ = self.socket.send(Message::Pong(payload)).await;
                }
                Some(Ok(_)) => {
                    self.socket.flush().await.map_err(rexrs::Error::transport)?;
                }
                Some(Err(err)) => return Err(rexrs::Error::transport(err)),
                None => {
                    return Ok(ControlWsFrame::Closed {
                        code: None,
                        reason: String::new(),
                    });
                }
            }
        }
    }

    async fn close(&mut self) -> rexrs::Result<()> {
        self.socket
            .close(None)
            .await
            .map_err(rexrs::Error::transport)
    }
}

/// Connect to the Rex control endpoint and complete the `HELLO`/`WELCOME` handshake.
pub async fn connect_control(
    endpoint: &str,
    label: &str,
    reconnect_token: Option<&str>,
) -> Result<ControlClient> {
    let socket = open_socket(endpoint, "/api/control", CONTROL_PROTOCOL, None).await?;
    let mut builder = AsyncRexClient::builder()
        .label(label)
        .name("tui-rex")
        .version(env!("CARGO_PKG_VERSION"))
        .api_revisions(MIN_API_REVISION..=MAX_API_REVISION)
        .kind(ClientKind::App);
    if let Some(token) = reconnect_token {
        builder = builder.reconnect_token(token);
    }
    let mut client = tokio::time::timeout(
        Duration::from_secs(8),
        builder.connect_with(DetachedTransport {
            socket,
            detached: HashMap::new(),
            next_detached: 0,
            max_message_bytes: 0,
        }),
    )
    .await
    .context("Rex control WELCOME timed out")??;
    let rev = client.welcome().api_revision;
    anyhow::ensure!(
        (MIN_API_REVISION..=MAX_API_REVISION).contains(&rev),
        "Rex negotiated unsupported API revision {rev} (expected {MIN_API_REVISION}..={MAX_API_REVISION})"
    );
    client.transport().max_message_bytes = client.welcome().limits.max_message_bytes;
    Ok(client)
}

/// Parse a detached JSON-RPC response string into a typed reply or error.
pub fn parse_detached_response<T: serde::de::DeserializeOwned>(text: &str) -> Result<T> {
    #[derive(Deserialize)]
    struct WireError {
        code: String,
        status: Option<u16>,
        message: String,
    }
    #[derive(Deserialize)]
    struct Envelope<P> {
        payload: Option<P>,
        error: Option<WireError>,
    }
    let env: Envelope<T> = serde_json::from_str(text)?;
    if let Some(err) = env.error {
        return Err(
            rexrs::ApiError::from_wire(&err.code, err.status.unwrap_or(0), err.message).into(),
        );
    }
    env.payload
        .context("Rex response missing both payload and error")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::{Error as WsError, http::Response};

    #[test]
    fn parses_and_normalizes_endpoints() {
        for (raw, want) in [
            ("ws://127.0.0.1:1", "ws://127.0.0.1:1"),
            ("https://studio.ts.net", "https://studio.ts.net"),
            ("tcp://10.0.0.2:9000", "ws://10.0.0.2:9000"),
            ("/tmp/rex.sock", "unix:///tmp/rex.sock"),
            ("unix:///tmp/a%20b.sock", "unix:///tmp/a b.sock"),
        ] {
            assert_eq!(parse_endpoint(raw).unwrap(), want);
        }
        for bad in [
            "foo://bar",
            "studio",
            "studio:9000",
            "unix://",
            "wss://",
            "ssh://studio",
        ] {
            assert!(parse_endpoint(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn connects_to_bracketed_ipv6_hosts() {
        let Ok(listener) = tokio::net::TcpListener::bind("[::1]:0").await else {
            return; // no IPv6 on this machine
        };
        let port = listener.local_addr().unwrap().port();
        let endpoint = parse_endpoint(&format!("tcp://[::1]:{port}")).unwrap();
        let url = url::Url::parse(&endpoint).unwrap();
        assert!(open_io(&endpoint, &url).await.is_ok());
    }

    #[test]
    fn access_denied_needs_a_typed_refusal() {
        let http = |status: u16| {
            let resp = Response::builder().status(status).body(None).unwrap();
            anyhow::Error::from(WsError::Http(Box::new(resp))).context("WebSocket handshake failed")
        };
        assert!(is_access_denied(&http(401)));
        assert!(is_access_denied(&http(403)));
        assert!(!is_access_denied(&http(502)));
        for (reason, denied) in [
            ("device is not paired", true),
            ("authentication required", true),
            ("no common API revision", false),
        ] {
            let closed = rexrs::Error::Closed {
                code: Some(1008),
                reason: reason.into(),
            };
            assert_eq!(is_access_denied(&closed.into()), denied, "{reason}");
        }
        // Port 14010 contains "401": unreachable, not refused.
        let refused = anyhow::anyhow!("failed to connect to 127.0.0.1:14010: Connection refused");
        assert!(!is_access_denied(&refused));
    }
}

#[cfg(all(test, not(target_os = "macos")))]
mod socket_path_tests {
    use super::*;

    #[test]
    fn default_socket_path_falls_back_to_state_dir_and_prefers_existing_socket() {
        let root = std::env::temp_dir().join(format!("tui-rex-sock-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let runtime = root.join("runtime");
        let state = root.join("state");
        let home = root.join("home");

        // Neither exists: prefers XDG_RUNTIME_DIR when set, else XDG_STATE_HOME / HOME/.local/state,
        // else /run/user/<uid>.
        assert_eq!(
            resolve_unix_socket_path(Some(runtime.clone()), None, Some(home.clone()), 1000),
            runtime.join("rex/server.sock"),
        );
        assert_eq!(
            resolve_unix_socket_path(None, None, Some(home.clone()), 1000),
            home.join(".local/state/rex/run/server.sock"),
        );
        assert_eq!(
            resolve_unix_socket_path(None, Some(state.clone()), Some(home.clone()), 1000),
            state.join("rex/run/server.sock"),
        );
        assert_eq!(
            resolve_unix_socket_path(None, None, None, 1000),
            PathBuf::from("/run/user/1000/rex/server.sock"),
        );

        // When only the state-dir socket exists (even if XDG_RUNTIME_DIR is set), prefer it.
        let state_sock = home.join(".local/state/rex/run/server.sock");
        std::fs::create_dir_all(state_sock.parent().unwrap()).unwrap();
        std::fs::write(&state_sock, b"").unwrap();
        assert_eq!(
            resolve_unix_socket_path(Some(runtime.clone()), None, Some(home.clone()), 1000),
            state_sock,
        );

        // When the runtime-dir socket also exists, runtime-dir wins.
        let runtime_sock = runtime.join("rex/server.sock");
        std::fs::create_dir_all(runtime_sock.parent().unwrap()).unwrap();
        std::fs::write(&runtime_sock, b"").unwrap();
        assert_eq!(
            resolve_unix_socket_path(Some(runtime.clone()), None, Some(home.clone()), 1000),
            runtime_sock,
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
