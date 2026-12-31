//! Connect mode — Portal dials Hearth relay via WebSocket (reverse path for NAT traversal).
//! The CN relay is scoped to the Heart ID. Other relays use the host root.
//!
//! D-077 (Portal Relay 独立化): duplex relay with explicit heartbeat.
//! D-078 (断连不立即注销工具): client treats heartbeat loss as disconnect and reconnects;
//! server-side grace lives in `hearth::portal_relay`.

use std::future::Future;
use std::io::Read;
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::sync::Mutex;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tracing::{info, warn, Instrument};

use crate::tools::ToolHost;

const CN_RELAY_HOST: &str = "api.beings.global";

fn valid_being_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

// Inspect individual path segments without changing how Home spelled the HTTP directory.
fn valid_cn_directory(path: &str) -> bool {
    let Some(directory) = path.strip_suffix('/') else { return false };
    directory.split('/').all(|segment| {
        if !segment.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'~' | b'%')) {
            return false;
        }
        // Invalid escapes leave a '%' behind, as does a second layer of encoding.
        percent_encoding::percent_decode_str(segment).decode_utf8().is_ok_and(|decoded| {
            !matches!(decoded.as_ref(), "" | "." | "..") &&
                !decoded.chars().any(|c| c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | '%'))
        })
    })
}

#[derive(Clone)]
pub(crate) enum RelayAuth {
    Loom(String),
    Header(reqwest::header::HeaderValue),
}

pub(crate) struct Connection {
    pub host: String,
    pub being_id: String,
    pub auth: RelayAuth,
    pub client_endpoint: Option<String>,
    pub callback_url: String,
    relay_url: String,
}

impl Connection {
    pub fn loom(link: &str) -> Result<Self> {
        let (host, being_id, token) = parse_loom_link(link)?;
        let relay_url = derive_relay_url(&host, &being_id);
        let client_endpoint = url::Url::parse(link).ok().map(|mut url| {
            url.set_query(None);
            url.set_fragment(None);
            url.as_str().trim_end_matches('/').to_owned()
        });
        let callback_url = crate::callback_url(link, &host, &being_id);
        Ok(Self { host, being_id, auth: RelayAuth::Loom(token), client_endpoint, callback_url, relay_url })
    }

    /// Desktop sends the credential once, separately from the public instance directory.
    pub fn desktop(
        endpoint: &str,
        heart_id: Option<&std::ffi::OsStr>,
        relay_endpoint: Option<&std::ffi::OsStr>,
        input: impl Read,
    ) -> Result<Self> {
        // Match the original spelling so URL normalization cannot hide other paths or authorities.
        let (host, path) = endpoint.strip_prefix("https://")
            .and_then(|rest| rest.split_once('/'))
            .context("Invalid desktop relay endpoint")?;
        let (being_id, client_endpoint, callback_url) = match host {
            CN_RELAY_HOST if valid_cn_directory(path) => {
                // The CN directory is opaque. Only Home's independent ID names the relay.
                let id = heart_id.and_then(|id| id.to_str()).filter(|id| valid_being_id(id))
                    .context("Invalid desktop Heart ID")?;
                (id, endpoint, format!("{endpoint}api/callback"))
            }
            "echo.beings.town" if heart_id.is_none() => {
                let id = path.strip_suffix('/').unwrap_or(path);
                anyhow::ensure!(valid_being_id(id), "Invalid desktop relay endpoint");
                let base = endpoint.trim_end_matches('/');
                (id, base, format!("{base}/api/callback"))
            }
            _ => anyhow::bail!("Invalid desktop relay endpoint"),
        };
        let relay_url = derive_relay_url(host, being_id);
        if let Some(requested) = relay_endpoint {
            // The supplied address can only confirm the route for this exact instance.
            anyhow::ensure!(
                host == CN_RELAY_HOST && requested == relay_url.as_str(),
                "Invalid desktop WebSocket relay endpoint"
            );
        }

        // Read through EOF, including one extra byte to detect oversized or multiline input.
        let mut bytes = Vec::new();
        input.take(2050).read_to_end(&mut bytes)?;
        let secret = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
        anyhow::ensure!(
            (1..=2048).contains(&secret.len()) && secret.iter().all(u8::is_ascii_graphic),
            "Invalid desktop relay credential"
        );
        let mut header = reqwest::header::HeaderValue::from_bytes(secret)?;
        header.set_sensitive(true);
        Ok(Self {
            host: host.into(), being_id: being_id.into(), auth: RelayAuth::Header(header),
            client_endpoint: Some(client_endpoint.into()), callback_url, relay_url,
        })
    }
}

/// Portal → relay JSON handshake ping interval (D-077).
/// Reduced from 30s to 15s in v0.7.1 to shrink the no-activity window
/// on platforms (Windows) where network devices may kill idle TCP.
const HEARTBEAT_INTERVAL_SECS: u64 = 15;
/// If no relay frame is received within this window, reconnect (D-077).
const HEARTBEAT_TIMEOUT_SECS: u64 = 90;

#[derive(Deserialize)]
struct HandshakeResponse {
    ok: bool,
    #[serde(default)]
    relay_keepalive: Option<String>,
    #[serde(default)]
    error: serde_json::Value,
    #[serde(default)]
    code: serde_json::Value,
    #[serde(default)]
    message: serde_json::Value,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RejectionKind {
    Terminal,
    Transient,
    Legacy,
}

#[derive(Debug)]
struct HandshakeRejected {
    kind: RejectionKind,
    detail: String,
}

impl std::fmt::Display for HandshakeRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "relay rejected handshake: {}", self.detail)
    }
}
impl std::error::Error for HandshakeRejected {}

impl HandshakeResponse {
    fn rejection(&self, token: &str) -> HandshakeRejected {
        let code = self.code.as_str()
            .or_else(|| self.error["code"].as_str())
            .or_else(|| self.error.as_str());
        let kind = match code {
            Some("rejected") => RejectionKind::Terminal,
            Some("being_not_running" | "being_frozen" | "relay_slots_exhausted") => RejectionKind::Transient,
            _ => RejectionKind::Legacy,
        };
        // Select diagnostic fields only; never serialize the response or echoed handshake.
        let fields = [&self.code, &self.message, &self.error,
            &self.error["code"], &self.error["message"]];
        let detail = fields.into_iter().filter_map(|value| value.as_str())
            .collect::<Vec<_>>().join("; ");
        let detail = if token.is_empty() { detail } else { detail.replace(token, "[redacted]") };
        // Redact before truncation, including quoted credential values containing spaces.
        let credentials = regex::Regex::new(r#"(?i)(?:[\w-]*(?:token|secret|password|api[_-]?key)|authorization)["']?\s*[:=]\s*(?:"[^"]*"|'[^']*'|(?:bearer\s+)?[^\s,;&}]+)"#).unwrap();
        let detail = credentials.replace_all(&detail, "[credential redacted]");
        let urls = regex::Regex::new(r#"(?i)(?:https?|wss?)://[^\s"'<>]+"#).unwrap();
        let detail = urls.replace_all(&detail, "[url redacted]");
        let detail: String = detail.chars().map(|c| if c.is_control() { ' ' } else { c }).take(512).collect();
        HandshakeRejected {
            kind,
            detail: if detail.trim().is_empty() { "reason_not_provided".into() } else { detail },
        }
    }
}

/// Build relay handshake JSON (`portal_name` identifies this Portal instance; D-077).
pub(crate) fn relay_handshake_json(being_id: &str, loom_token: &str, portal_name: &str) -> serde_json::Value {
    serde_json::json!({
        "being_id": being_id,
        "loom_token": loom_token,
        "portal_name": portal_name,
    })
}

/// Parse a Loom link: `https://host[:port]/being/?token=...` → (host_with_port, being_id, token).
pub fn parse_loom_link(s: &str) -> Result<(String, String, String)> {
    let s = s.trim();
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .ok_or_else(|| anyhow::anyhow!("Loom link must start with http:// or https://"))?;
    let (host_port, path_and_query) = rest
        .split_once('/')
        .unwrap_or((rest, ""));
    // An explicit HTTPS default port must select the same CN relay and process lock.
    let host = match host_port.strip_suffix(":443") {
        Some(name) if s.starts_with("https://") && name.eq_ignore_ascii_case(CN_RELAY_HOST) => CN_RELAY_HOST,
        _ => host_port,
    }.to_string();
    let (path_part, query) = path_and_query
        .split_once('?')
        .unwrap_or((path_and_query, ""));
    let being_id = path_part
        .trim_matches('/')
        .split('/')
        .find(|x| !x.is_empty())
        .ok_or_else(|| anyhow::anyhow!("missing being id in URL path"))?
        .to_string();
    if host.eq_ignore_ascii_case(CN_RELAY_HOST) {
        anyhow::ensure!(valid_being_id(&being_id), "Invalid relay instance ID");
    }
    let mut token = None;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "token" {
                token = Some(v.to_string());
                break;
            }
        }
    }
    let token = token.ok_or_else(|| anyhow::anyhow!("missing token query parameter"))?;
    Ok((host, being_id, token))
}

fn derive_relay_url(host: &str, being_id: &str) -> String {
    if host.eq_ignore_ascii_case(CN_RELAY_HOST) {
        return format!("wss://{CN_RELAY_HOST}/{being_id}/_relay");
    }
    let scheme = if is_loopback_host(host) { "ws" } else { "wss" };
    format!("{scheme}://{host}/_relay")
}

pub(crate) fn is_loopback_host(host: &str) -> bool {
    // Deliberately conservative: localhost. and IPv4-mapped IPv6 addresses
    // retain TLS. Only exact localhost and native loopback IPs permit plaintext.
    url::Url::parse(&format!("http://{host}")).is_ok_and(|url| match url.host() {
        Some(url::Host::Domain("localhost")) => true,
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        _ => false,
    })
}

/// Run connect mode with automatic reconnect (exponential backoff, 2s..30s + jitter).
pub async fn connect_and_serve(
    connection: &Connection,
    tool_host: &ToolHost,
    portal_name: &str,
    shutdown: impl Future<Output = ()>,
) {
    tokio::pin!(shutdown);
    let Connection { host, being_id, auth, relay_url, .. } = connection;
    let token = match auth {
        RelayAuth::Loom(token) => token.as_str(),
        RelayAuth::Header(header) => header.to_str().expect("validated visible ASCII"),
    };
    info!(
        pid = std::process::id(), version = crate::protocol::PORTAL_VERSION,
        "Portal connect mode: relay {} (being_id={}, portal_name={}, host={})",
        relay_url, being_id, portal_name, host
    );

    let mut backoff = Duration::from_secs(BACKOFF_MIN_SECS);
    let mut attempt: u64 = 0;
    loop {
        attempt += 1;
        tool_host.set_connection_state(crate::tools::status::ConnectionState::Connecting);
        crate::connection_status::publish("connecting");
        let session_start = Instant::now();
        let mut rejection = None;
        match run_one_session(relay_url, being_id, token, tool_host, portal_name, &mut shutdown)
            .instrument(tracing::info_span!("relay_session", attempt, pid = std::process::id())).await {
            Ok(SessionEnd::Shutdown) => return,
            Ok(SessionEnd::Reconnect) => {
                backoff = Duration::from_secs(BACKOFF_MIN_SECS);
                info!("relay session ended cleanly; reconnecting in {:?}", backoff);
            }
            Err(e) => {
                rejection = e.downcast_ref::<HandshakeRejected>().map(|error| error.kind);
                // Healthy sessions can end in errors too (e.g. heartbeat timeout).
                // Reset their backoff so long-lived clients do not ratchet up to 30s.
                if rejection == Some(RejectionKind::Terminal) {
                    warn!(attempt, "relay will wait for shutdown without retrying: {e:#}");
                } else if session_start.elapsed() > Duration::from_secs(HEALTHY_SESSION_SECS) {
                    backoff = Duration::from_secs(BACKOFF_MIN_SECS);
                    info!(
                        "relay session ran {}s before error, resetting backoff: {e:#}",
                        session_start.elapsed().as_secs()
                    );
                } else {
                    warn!(
                        attempt, pid = std::process::id(), elapsed_ms = session_start.elapsed().as_millis() as u64,
                        "relay session error after {}s: {e:#}; retry in {:?}",
                        session_start.elapsed().as_secs(),
                        backoff
                    );
                }
            }
        }
        let rejected = matches!(rejection, Some(RejectionKind::Terminal | RejectionKind::Legacy));
        tool_host.set_connection_state(if rejected { crate::tools::status::ConnectionState::Rejected }
            else { crate::tools::status::ConnectionState::Retrying });
        crate::connection_status::publish(if rejected { "handshake_rejected" } else { "retrying" });
        if rejection == Some(RejectionKind::Terminal) {
            // Exiting would make the supervisor relaunch us with the same rejected credential.
            return shutdown.await;
        }
        let retry_ms = backoff_sleep_ms(backoff, jitter_ratio());
        info!(attempt, pid = std::process::id(), retry_ms, handshake_rejected = rejected, "relay retry scheduled");
        tokio::select! {
            _ = &mut shutdown => return,
            _ = tokio::time::sleep(Duration::from_millis(retry_ms)) => {}
        }
        backoff = next_backoff(backoff);
    }
}

/// Reconnect backoff floor (also the reset value).
const BACKOFF_MIN_SECS: u64 = 2;
/// Reconnect backoff ceiling.
const BACKOFF_MAX_SECS: u64 = 30;
/// A session living longer than this counts as healthy: its error is a normal
/// session end (heartbeat timeout), not a connect failure, so backoff resets.
const HEALTHY_SESSION_SECS: u64 = 60;
/// Never sleep less than this between reconnects (protects the relay from a
/// hot reconnect loop when backoff is at its floor and jitter is negative).
const BACKOFF_FLOOR_MS: u64 = 1000;

/// Pseudo-random jitter ratio in `[-0.3, 0.3)`, derived from the clock so no
/// RNG dependency is needed. Spreads reconnects when many Portals restart together.
fn jitter_ratio() -> f64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    std::time::SystemTime::now().hash(&mut h);
    // 0.0..1.0 → -0.3..0.3
    ((h.finish() % 10_000) as f64 / 10_000.0) * 0.6 - 0.3
}

/// Apply `ratio` jitter to `backoff`, clamped to [`BACKOFF_FLOOR_MS`].
fn backoff_sleep_ms(backoff: Duration, ratio: f64) -> u64 {
    let base = backoff.as_millis() as f64;
    let jittered = base + base * ratio;
    if jittered < BACKOFF_FLOOR_MS as f64 {
        BACKOFF_FLOOR_MS
    } else {
        jittered as u64
    }
}

/// Double the backoff, clamped to `[BACKOFF_MIN_SECS, BACKOFF_MAX_SECS]`.
fn next_backoff(backoff: Duration) -> Duration {
    let secs = backoff
        .as_secs()
        .saturating_mul(2)
        .clamp(BACKOFF_MIN_SECS, BACKOFF_MAX_SECS);
    Duration::from_secs(secs)
}

type RelaySocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

#[derive(Debug)]
enum SessionEnd {
    Reconnect,
    Shutdown,
}

// Only static labels cross the wire. Keep error chains (including typed
// handshake rejections) local for diagnostics and connection state.
enum Disconnect {
    Failure(&'static str, anyhow::Error),
    PeerClosed(u16),
}

impl Disconnect {
    fn peer_close(frame: Option<CloseFrame<'_>>) -> Self {
        Self::PeerClosed(frame.map(|f| u16::from(f.code)).unwrap_or(1005))
    }
}

async fn connect_socket(relay_url: &str) -> Result<RelaySocket> {
    // D-077 v0.7.1: create TCP stream with keepalive to prevent
    // silent connection death on Windows / behind NATs.
    let parsed: url::Url = relay_url.parse().context("parse relay URL")?;
    let host = parsed.host_str().unwrap_or("localhost");
    let default_port = if parsed.scheme() == "wss" { 443 } else { 80 };
    let port = parsed.port_or_known_default().unwrap_or(default_port);
    let addr = format!("{host}:{port}");
    let tcp = tokio::time::timeout(Duration::from_secs(15), tokio::net::TcpStream::connect(&addr))
        .await
        .with_context(|| format!("TCP connect to relay {addr} timed out (15s)"))?
        .with_context(|| format!("TCP connect to relay {addr}"))?;
    info!(stage = "tcp_connected", "relay transport ready");
    // TCP keepalive: 15s idle + 5s probe interval (survives NAT/firewall idle timeouts)
    let sock_ref = socket2::SockRef::from(&tcp);
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(15))
        .with_interval(Duration::from_secs(5));
    let _ = sock_ref.set_tcp_keepalive(&keepalive);
    let _ = sock_ref.set_nodelay(true);
    let (ws, _) = tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::client_async_tls_with_config(
            relay_url,
            tcp,
            Some(tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
                max_message_size: Some(16 * 1024 * 1024),
                max_frame_size: Some(16 * 1024 * 1024),
                ..Default::default()
            }),
            None,
        ),
    )
    .await
    .with_context(|| format!("TLS/WS handshake to relay {relay_url} timed out (15s)"))?
    .with_context(|| format!("WebSocket connect to relay {relay_url}"))?;
    info!(stage = "websocket_connected", "relay transport ready");
    Ok(ws)
}

async fn run_one_session(
    relay_url: &str,
    being_id: &str,
    token: &str,
    tool_host: &ToolHost,
    portal_name: &str,
    mut shutdown: impl Future<Output = ()> + Unpin,
) -> Result<SessionEnd> {
    let mut ws = tokio::select! {
        _ = &mut shutdown => return Ok(SessionEnd::Shutdown),
        result = connect_socket(relay_url) => result?,
    };

    // Borrow the socket so cancelling the session drops all bridges and
    // releases the writer before the owner attempts the final frame.
    let failure_code = Some(CloseCode::Library(4000));
    let (reason, code, result) = tokio::select! {
        _ = shutdown => ("shutdown", Some(CloseCode::Normal), Ok(SessionEnd::Shutdown)),
        outcome = serve_socket(&mut ws, being_id, token, tool_host, portal_name) => match outcome {
            Ok(()) => ("send_bridge_closed", failure_code, Ok(SessionEnd::Reconnect)),
            Err(Disconnect::Failure(reason, error)) => (reason, failure_code, Err(error)),
            Err(Disconnect::PeerClosed(code)) => (
                "peer_close", None, Err(anyhow::anyhow!("relay WebSocket closed (code={code})")),
            ),
        },
    };
    let close_status = finish_socket(&mut ws, code, reason).await;
    info!(reason = %reason, close_status = %close_status, "relay disconnected");
    result
}

async fn finish_socket<S>(
    ws: &mut WebSocketStream<S>,
    code: Option<CloseCode>,
    reason: &'static str,
) -> &'static str
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let close = async {
        match code {
            Some(code) => {
                ws.close(Some(CloseFrame {
                    code,
                    reason: reason.into(),
                }))
                .await?;
                // Dropping a Windows TCP socket with an unread pong can reset the
                // connection before the peer receives our close. Finish the handshake
                // within the same deadline as the write.
                while let Some(Ok(message)) = ws.next().await {
                    if message.is_close() {
                        break;
                    }
                }
                Ok(())
            }
            // Tungstenite already queued the reply. Never overwrite a peer close.
            None => ws.flush().await,
        }
    };
    // A congested writer must never hold up reconnection or shutdown indefinitely.
    match tokio::time::timeout(Duration::from_secs(1), close).await {
        Ok(Ok(())) => "flushed",
        Ok(Err(_)) => "failed",
        Err(_) => "timeout",
    }
}

async fn serve_socket(
    ws: &mut RelaySocket,
    being_id: &str,
    token: &str,
    tool_host: &ToolHost,
    portal_name: &str,
) -> Result<(), Disconnect> {
    use Disconnect::Failure;

    let handshake = relay_handshake_json(being_id, token, portal_name);
    tokio::time::timeout(
        Duration::from_secs(10),
        ws.send(Message::Text(handshake.to_string())),
    )
    .await
    .map_err(|_| {
        Failure(
            "error:handshake_send_timeout",
            anyhow::anyhow!("relay handshake send timed out"),
        )
    })?
    .map_err(|e| Failure("error:handshake_send", e.into()))?;

    let resp = match tokio::time::timeout(Duration::from_secs(10), ws.next()).await {
        Ok(Some(Ok(Message::Text(t)))) => t,
        Ok(Some(Ok(Message::Close(frame)))) => return Err(Disconnect::peer_close(frame)),
        Ok(Some(Ok(_))) => {
            return Err(Failure(
                "error:handshake_format",
                anyhow::anyhow!("unexpected non-text response"),
            ))
        }
        Ok(Some(Err(e))) => return Err(Failure("error:handshake_receive", e.into())),
        Ok(None) => {
            return Err(Failure(
                "error:handshake_eof",
                anyhow::anyhow!("ws closed before handshake response"),
            ))
        }
        Err(_) => {
            return Err(Failure(
                "error:handshake_response_timeout",
                anyhow::anyhow!("handshake response timeout"),
            ))
        }
    };

    let handshake_resp: HandshakeResponse =
        serde_json::from_str(&resp).map_err(|e| Failure("error:handshake_json", e.into()))?;
    if !handshake_resp.ok {
        return Err(Failure(
            "error:handshake_rejected",
            handshake_resp.rejection(token).into(),
        ));
    }
    let supports_text_keepalive = handshake_resp.relay_keepalive.as_deref() == Some("text-v1");

    info!("Portal relay handshake OK — starting MCP server on WebSocket bridge");
    tool_host.set_connection_state(crate::tools::status::ConnectionState::Connected);
    crate::connection_status::publish("connected");

    let (portal_stream, bridge_stream) = tokio::io::duplex(65536);

    let (ws_write, mut ws_read) = ws.split();
    let ws_write = Mutex::new(ws_write);
    let last_seen = Mutex::new(Instant::now());

    let (bridge_read, mut bridge_write) = tokio::io::split(bridge_stream);
    let mut bridge_reader = tokio::io::BufReader::new(bridge_read);

    let ws_to_bridge = async {
        while let Some(msg) = ws_read.next().await {
            *last_seen.lock().await = Instant::now();
            match msg {
                Ok(Message::Text(t)) => {
                    // The liveness timestamp is updated above; never leak the ACK into MCP.
                    if t.starts_with("{\"type\":\"keepalive_ack\"") {
                        continue;
                    }
                    let mut data = t.as_bytes().to_vec();
                    data.push(b'\n');
                    tokio::io::AsyncWriteExt::write_all(&mut bridge_write, &data)
                        .await
                        .map_err(|e| Failure("recv_bridge_closed", e.into()))?;
                }
                Ok(Message::Ping(payload)) => {
                    // tokio-tungstenite may auto-reply when using unsplit stream; we split,
                    // so reply explicitly (D-077).
                    let mut w = ws_write.lock().await;
                    w.send(Message::Pong(payload))
                        .await
                        .map_err(|e| Failure("error:pong_send", e.into()))?;
                }
                Ok(Message::Pong(_)) => {}
                Ok(Message::Close(frame)) => return Err(Disconnect::peer_close(frame)),
                Ok(_) => {}
                Err(error) => return Err(Failure("error:ws_receive", error.into())),
            }
        }
        Err(Failure(
            "error:ws_eof",
            anyhow::anyhow!("relay WebSocket reached EOF"),
        ))
    };

    let bridge_to_ws = async {
        let mut line = Vec::new();
        loop {
            line.clear();
            match crate::mcp::limits::read_line(&mut bridge_reader, &mut line, 16 * 1024 * 1024).await {
                Ok(0) => {
                    return Err(Failure(
                        "send_bridge_closed",
                        anyhow::anyhow!("relay outbound MCP bridge reached EOF"),
                    ))
                }
                Ok(_) => {
                    let text =
                        std::str::from_utf8(&line).map_err(|e| Failure("error:bridge_utf8", e.into()))?;
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        ws_write
                            .lock()
                            .await
                            .send(Message::Text(trimmed.to_string()))
                            .await
                            .map_err(|e| Failure("error:ws_send", e.into()))?;
                    }
                }
                Err(error) => return Err(Failure("error:bridge_read", error)),
            }
        }
    };

    let heartbeat = async {
        let mut interval = tokio::time::interval(Duration::from_secs(HEARTBEAT_INTERVAL_SECS));
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            {
                let last_seen = *last_seen.lock().await;
                if Instant::now().saturating_duration_since(last_seen)
                    > Duration::from_secs(HEARTBEAT_TIMEOUT_SECS)
                {
                    return Err(Failure(
                        "heartbeat_timeout",
                        anyhow::anyhow!(
                            "no relay heartbeat response within {}s (D-077)",
                            HEARTBEAT_TIMEOUT_SECS
                        ),
                    ));
                }
            }
            let heartbeat_message = if supports_text_keepalive {
                Message::Text("{\"type\":\"keepalive\"}".into())
            } else {
                Message::Ping(b"hp".to_vec())
            };
            // Include lock acquisition: a stuck response writer must not
            // prevent the liveness task from returning control to reconnect.
            tokio::time::timeout(Duration::from_secs(10), async {
                ws_write.lock().await.send(heartbeat_message).await
            })
            .await
            .map_err(|_| {
                Failure(
                    "error:heartbeat_write_timeout",
                    anyhow::anyhow!("relay heartbeat write timed out"),
                )
            })?
            .map_err(|e| Failure("error:heartbeat_send", e.into()))?;
        }
    };
    // Keep bridge and handler futures owned by this session. Any disconnect
    // cancels all four together, including pending MCP calls; no detached
    // bridge can retain the socket or deliver an old response after reconnect.
    let mut relay_host=tool_host.clone();
    relay_host.authenticated_relay=true;
    tokio::select! {
        result = crate::handle_connection(portal_stream, &relay_host, portal_name, None) => result.map_err(|e| Failure("error:mcp", e)),
        result = heartbeat => result,
        result = ws_to_bridge => result,
        result = bridge_to_ws => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_requires_a_trusted_instance_directory() {
        for endpoint in [
            "https://echo.beings.town/Ab9",
            "https://echo.beings.town/Ab9/",
        ] {
            let connection = Connection::desktop(endpoint, None, None, &b"fixture+/#?&=~\n"[..]).unwrap();
            assert_eq!(connection.being_id, "Ab9");
            assert_eq!(connection.client_endpoint.as_deref(), Some("https://echo.beings.town/Ab9"));
            assert_eq!(connection.callback_url, "https://echo.beings.town/Ab9/api/callback");
            assert_eq!(connection.relay_url, "wss://echo.beings.town/_relay");
            let RelayAuth::Header(value) = connection.auth else { panic!("expected relay header") };
            assert!(value.is_sensitive());
            assert_eq!(value, "fixture+/#?&=~");
        }
        for endpoint in [
            "http://echo.beings.town/Ab9",
            "https://localhost/Ab9",
            "https://echo.beings.town.invalid/Ab9",
            "https://echo.beings.town:444/Ab9",
            "https://user@echo.beings.town/Ab9",
            "https://echo.beings.town@invalid.test/Ab9",
            "https://echo.beings.town/",
            "https://echo.beings.town/Ab9//",
            "https://echo.beings.town/other/../Ab9",
            "https://echo.beings.town/Ab9%2Fother",
            "https://echo.beings.town/Ab9/?token=fixture",
            "https://echo.beings.town/Ab9?",
            "https://echo.beings.town/Ab9#fragment",
        ] {
            let error = Connection::desktop(endpoint, None, None, &b"fixture\n"[..]).err().unwrap();
            assert_eq!(error.to_string(), "Invalid desktop relay endpoint");
        }
    }

    #[test]
    fn desktop_keeps_the_cn_directory_opaque_and_separate_from_the_heart_id() {
        for endpoint in [
            "https://api.beings.global/Ab9/",
            "https://api.beings.global/V2/shard-1/Handle_2.3~/",
            "https://api.beings.global/Foo/%41%62%E5%90%8D/",
        ] {
            let connection = Connection::desktop(endpoint, Some("Ab9".as_ref()), None, &b"fixture"[..]).unwrap();
            assert_eq!(connection.being_id, "Ab9");
            assert_eq!(connection.client_endpoint.as_deref(), Some(endpoint));
            assert_eq!(connection.callback_url, format!("{endpoint}api/callback"));
            assert_eq!(connection.relay_url, "wss://api.beings.global/Ab9/_relay");
        }
        for id in [None, Some(""), Some("a/b"), Some("a?token=fixture"), Some("..")] {
            let mut input = &b"fixture\n"[..];
            let result = Connection::desktop("https://api.beings.global/Ab9/", id.map(AsRef::as_ref), None, &mut input);
            assert_eq!(result.err().unwrap().to_string(), "Invalid desktop Heart ID");
            assert_eq!(input, b"fixture\n");
        }
    }

    #[test]
    fn desktop_checks_the_raw_cn_directory_before_reading_credentials() {
        for suffix in [
            ":443/Ab9/", "@elsewhere.test/foo/", ".evil.test/foo/", "/", "//", "/Ab9", "/Ab9//",
            "/ab/foo/../", "/./", "/x/.%2e/", "/x/%2E/", "/a%2fb/", "/a%5Cb/", "/a\\b/",
            "/%252F/", "/a%00/", "/a%0a/", "/a%C2%80/", "/a%23/", "/a%3f/", "/%ff/",
            "/foo%/", "/a?foo=/", "/a#foo/", "/a /", "/a%zz/",
        ] {
            let endpoint = format!("https://api.beings.global{suffix}");
            let mut input = &b"fixture\n"[..];
            let result = Connection::desktop(&endpoint, Some("Ab9".as_ref()), None, &mut input);
            assert_eq!(result.err().unwrap().to_string(), "Invalid desktop relay endpoint");
            assert_eq!(input, b"fixture\n");
        }
    }

    #[test]
    fn desktop_confirms_the_exact_cn_relay_before_reading_credentials() {
        let directory = "https://api.beings.global/Route/Xy7/";
        let expected = "wss://api.beings.global/Ab9/_relay";
        let id = Some("Ab9".as_ref());
        let connection = Connection::desktop(directory, id, Some(expected.as_ref()), &b"fixture\n"[..]).unwrap();
        assert_eq!(connection.relay_url, expected);
        for address in [
            "",
            "ws://api.beings.global/Ab9/_relay",
            "wss://api.beings.global/_relay",
            "wss://api.beings.global/ab9/_relay",
            "wss://api.beings.global/Ab9/_relay/",
            "wss://api.beings.global/other/../Ab9/_relay",
            "wss://api.beings.global/Ab9/_relay?token=token-in-invalid-override",
            "wss://api.beings.global/Ab9/_relay#other",
            "wss://api.beings.global:443/Ab9/_relay",
            "wss://api.beings.global@invalid.test/Ab9/_relay",
            "wss://echo.beings.town/_relay",
        ] {
            let mut input = &b"fixture\n"[..];
            let error = Connection::desktop(directory, id, Some(address.as_ref()), &mut input).err().unwrap();
            assert_eq!(error.to_string(), "Invalid desktop WebSocket relay endpoint");
            assert_eq!(input, b"fixture\n");
        }
        assert!(Connection::desktop("https://echo.beings.town/Ab9", None, Some(expected.as_ref()), &b"fixture"[..]).is_err());
    }

    #[test]
    fn cn_loom_default_port_keeps_the_same_instance_and_callback() {
        let relay = Connection::loom("https://API.beings.global:443/Ab9/?token=fixture").unwrap();
        assert_eq!(relay.host, CN_RELAY_HOST);
        assert_eq!(relay.relay_url, "wss://api.beings.global/Ab9/_relay");
        assert_eq!(relay.callback_url, "https://api.beings.global/Ab9/api/callback");
    }

    #[test]
    fn loom_scopes_only_the_cn_relay_to_the_instance() {
        for (host, url) in [
            ("api.beings.global", "wss://api.beings.global/H_e-9/_relay"),
            ("echo.beings.town", "wss://echo.beings.town/_relay"),
            ("api.beings.global.example", "wss://api.beings.global.example/_relay"),
        ] {
            let link = format!("https://{host}/H_e-9/?token=fixture");
            assert_eq!(Connection::loom(&link).unwrap().relay_url, url);
        }
        for id in ["..", "a%2Fb", "a#b"] {
            assert!(Connection::loom(&format!("https://api.beings.global/{id}/?token=fixture")).is_err());
        }
    }

    #[test]
    fn desktop_reads_one_bounded_visible_ascii_credential() {
        let parse = |input: &[u8]| Connection::desktop("https://echo.beings.town/a_0-9", None, None, input);
        assert!(parse(b"!").is_ok());
        assert!(parse(format!("{}\n", "~".repeat(2048)).as_bytes()).is_ok());
        for input in [
            b"".as_slice(), b"\n", b"fixture\nextra", b"fixture\n\n", b"fixture\r\n",
            b"fixture data", b"fixture\0", b"fixture\x7f", b"fixture\xff", &[b'a'; 2049],
        ] {
            let error = parse(input).err().unwrap();
            assert_eq!(error.to_string(), "Invalid desktop relay credential");
        }
    }

    #[test]
    fn only_exact_handshake_codes_change_retry_behavior() {
        use RejectionKind::*;
        for (response, kind) in [
            (r#"{"ok":false,"error":"rejected"}"#, Terminal),
            (r#"{"ok":false,"code":"rejected"}"#, Terminal),
            (r#"{"ok":false,"error":{"code":"rejected"}}"#, Terminal),
            (r#"{"ok":false,"error":"being_not_running"}"#, Transient),
            (r#"{"ok":false,"error":"being_frozen"}"#, Transient),
            (r#"{"ok":false,"error":"relay_slots_exhausted"}"#, Transient),
            (r#"{"ok":false,"message":"rejected"}"#, Legacy),
            (r#"{"ok":false,"error":"rejected by legacy relay"}"#, Legacy),
            (r#"{"ok":false}"#, Legacy),
        ] {
            let response: HandshakeResponse = serde_json::from_str(response).unwrap();
            assert_eq!(response.rejection("fixture").kind, kind);
        }
    }

    #[test]
    fn rejection_reason_is_bounded_and_does_not_echo_credentials() {
        let response: HandshakeResponse = serde_json::from_value(serde_json::json!({
            "ok": false, "code": "invalid_token",
            "error": { "message": "Denied supplied-value\nAuthorization: Bearer another-secret; password='has spaces'; https://host/?token=url-secret" },
            "loom_token": "echoed-secret", "request": { "token": "nested-secret" }
        })).unwrap();
        let reason = response.rejection("supplied-value").to_string();
        assert!(reason.contains("invalid_token"));
        for secret in ["supplied-value", "another-secret", "has spaces", "url-secret", "echoed-secret", "nested-secret", "\n"] {
            assert!(!reason.contains(secret), "leaked {secret}: {reason}");
        }
        let missing: HandshakeResponse = serde_json::from_str(r#"{"ok":false}"#).unwrap();
        assert!(missing.rejection("secret").to_string().contains("reason_not_provided"));
        let long: HandshakeResponse = serde_json::from_value(serde_json::json!({
            "ok": false, "error": "拒绝".repeat(1000)
        })).unwrap();
        assert_eq!(long.rejection("secret").detail.chars().count(), 512);
    }

    fn relay_host(root: &crate::kits::tests::TestKits) -> ToolHost {
        let mut config = crate::config::PortalConfig::default();
        config.security.workspace_root = root.0.clone();
        config.kits_enabled = false;
        config.subagent.enabled = false;
        ToolHost::new(&config)
    }

    async fn accept_hello(listener: &tokio::net::TcpListener) -> WebSocketStream<tokio::net::TcpStream> {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let hello = ws.next().await.unwrap().unwrap().into_text().unwrap();
        let hello: serde_json::Value = serde_json::from_str(&hello).unwrap();
        assert_eq!(hello["loom_token"], "fixture-secret");
        ws
    }

    #[tokio::test]
    async fn desktop_reuses_the_stdin_credential_only_in_each_first_frame() {
        check_desktop_reconnect("https://echo.beings.town/Ab9", None, "/_relay", r#"{"ok":false}"#).await;
    }

    #[tokio::test]
    async fn cn_desktop_reconnects_on_the_same_instance_after_a_transient_rejection() {
        check_desktop_reconnect(
            "https://api.beings.global/Instance/C9/",
            Some("Ab9"),
            "/Ab9/_relay",
            r#"{"ok":false,"error":"being_frozen"}"#,
        ).await;
    }

    async fn check_desktop_reconnect(directory: &str, id: Option<&str>, path: &str, rejection: &str) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut relay = Connection::desktop(directory, id.map(AsRef::as_ref), None, &b"fixture+/#?&=~\n"[..]).unwrap();
        // Substitute a loopback peer only after production endpoint validation.
        let url = url::Url::parse(&relay.relay_url).unwrap();
        relay.relay_url = format!("ws://{}{}", listener.local_addr().unwrap(), url.path());
        let root = crate::kits::tests::TestKits::new();
        let host = relay_host(&root);
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let server = async {
            for attempt in 0..2 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_hdr_async(socket,
                    |request: &tokio_tungstenite::tungstenite::handshake::server::Request, response| {
                        assert_eq!(request.uri(), path);
                        assert!(!request.headers().contains_key("X-Relay-Secret"));
                        assert!(!request.headers().contains_key("Authorization"));
                        Ok(response)
                    }).await.unwrap();
                let hello = ws.next().await.unwrap().unwrap().into_text().unwrap();
                assert_eq!(serde_json::from_str::<serde_json::Value>(&hello).unwrap(),
                    relay_handshake_json("Ab9", "fixture+/#?&=~", "test"));
                if attempt == 0 {
                    ws.send(Message::Text(rejection.into())).await.unwrap();
                    expect_close(&mut ws, CloseCode::Library(4000), "error:handshake_rejected").await;
                } else {
                    ws.send(Message::Text(r#"{"ok":true}"#.into())).await.unwrap();
                    assert!(ws.next().await.unwrap().unwrap().is_ping());
                    stop.send(()).unwrap();
                    expect_close(&mut ws, CloseCode::Normal, "shutdown").await;
                    break;
                }
            }
        };
        let client = connect_and_serve(&relay, &host, "test", async { stopped.await.unwrap() });
        tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(client, server) }).await.unwrap();
    }

    async fn expect_close(ws: &mut WebSocketStream<tokio::net::TcpStream>, code: CloseCode, reason: &str) {
        loop {
            match ws.next().await.unwrap().unwrap() {
                Message::Close(Some(frame)) => {
                    assert_eq!(frame.code, code);
                    assert_eq!(frame.reason, reason);
                    return;
                }
                Message::Ping(_) | Message::Text(_) => continue,
                other => panic!("unexpected message: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn rejected_handshake_waits_for_shutdown_without_redialing() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = Connection::loom(&format!(
            "http://{}/fixture/?token=fixture-secret", listener.local_addr().unwrap()
        )).unwrap();
        let root = crate::kits::tests::TestKits::new();
        let host = relay_host(&root);
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let server = async {
            let mut ws = accept_hello(&listener).await;
            ws.send(Message::Text(r#"{"ok":false,"error":"rejected"}"#.into())).await.unwrap();
            expect_close(&mut ws, CloseCode::Library(4000), "error:handshake_rejected").await;
            ws.flush().await.unwrap();
            // Allow for the full jitter range of the first retry (at most 2.6s).
            assert!(tokio::time::timeout(Duration::from_secs(3), listener.accept()).await.is_err());
            stop.send(()).expect("the rejected client should still be running");
        };
        let client = connect_and_serve(&relay, &host, "test", async { stopped.await.unwrap() });
        tokio::time::timeout(Duration::from_secs(8), async { tokio::join!(client, server) }).await.unwrap();
    }

    #[tokio::test]
    async fn websocket_rejection_is_typed_and_a_later_session_can_recover() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/_relay", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut ws = accept_hello(&listener).await;
            ws.send(Message::Text(
                serde_json::json!({
                    "ok": false, "error": "invalid credential fixture-secret"
                })
                .to_string(),
            ))
            .await
            .unwrap();
            expect_close(&mut ws, CloseCode::Library(4000), "error:handshake_rejected").await;

            let mut ws = accept_hello(&listener).await;
            ws.send(Message::Text(r#"{"ok":true}"#.into())).await.unwrap();
            assert!(ws.next().await.unwrap().unwrap().is_ping());
            ws.close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: "fixture-secret".into(),
            }))
            .await
            .unwrap();
            expect_close(&mut ws, CloseCode::Policy, "fixture-secret").await;
        });
        let root = crate::kits::tests::TestKits::new();
        let host = relay_host(&root);
        let error = run_one_session(
            &url,
            "fixture",
            "fixture-secret",
            &host,
            "test",
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert!(error.is::<HandshakeRejected>());
        assert!(error.to_string().contains("invalid credential"));
        assert!(!error.to_string().contains("fixture-secret"));
        let closed = run_one_session(
            &url,
            "fixture",
            "fixture-secret",
            &host,
            "test",
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert!(!closed.is::<HandshakeRejected>());
        assert!(closed.to_string().contains("code=1008"), "{closed:#}");
        assert!(!closed.to_string().contains("fixture-secret"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_closes_handshaking_and_connected_sockets_without_retry() {
        let root = crate::kits::tests::TestKits::new();
        let host = relay_host(&root);
        for connected in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let link = format!(
                "http://{}/fixture/?token=fixture-secret",
                listener.local_addr().unwrap()
            );
            let (stop, stopped) = tokio::sync::oneshot::channel();
            let server = async {
                let mut ws = accept_hello(&listener).await;
                if connected {
                    ws.send(Message::Text(r#"{"ok":true}"#.into())).await.unwrap();
                    assert!(ws.next().await.unwrap().unwrap().is_ping());
                }
                stop.send(()).unwrap();
                expect_close(&mut ws, CloseCode::Normal, "shutdown").await;
            };
            let connection = Connection::loom(&link).unwrap();
            let client = connect_and_serve(&connection, &host, "test", async { stopped.await.unwrap() });
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(client, server) })
                .await
                .unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_drains_a_pending_pong_until_the_peer_acknowledges_close() {
        use tokio_tungstenite::tungstenite::protocol::Role;

        let (client, server) = tokio::io::duplex(1024);
        let mut ws = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let mut peer = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        peer.send(Message::Pong(Default::default())).await.unwrap();
        let close = finish_socket(&mut ws, Some(CloseCode::Normal), "shutdown");
        tokio::pin!(close);
        tokio::select! {
            biased;
            result = &mut close => panic!("finished before peer acknowledgement: {result}"),
            message = peer.next() => assert!(message.unwrap().unwrap().is_close()),
        }
        peer.flush().await.unwrap();
        assert_eq!(close.await, "flushed");
    }

    #[tokio::test(start_paused = true)]
    async fn a_blocked_writer_cannot_stall_the_close() {
        use tokio_tungstenite::tungstenite::protocol::Role;

        let (client, _unread) = tokio::io::duplex(1);
        let mut ws = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let started = Instant::now();
        assert_eq!(
            finish_socket(&mut ws, Some(CloseCode::Normal), "shutdown").await,
            "timeout"
        );
        assert_eq!(started.elapsed(), Duration::from_secs(1));
    }

    #[tokio::test]
    async fn relay_silence_identifies_the_phase_on_the_wire() {
        let root = crate::kits::tests::TestKits::new();
        let host = relay_host(&root);
        for connected in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}/_relay", listener.local_addr().unwrap());
            let server = async {
                let mut ws = accept_hello(&listener).await;
                let reason = if connected {
                    ws.send(Message::Text(r#"{"ok":true,"relay_keepalive":"text-v1"}"#.into()))
                        .await
                        .unwrap();
                    let beat = ws.next().await.unwrap().unwrap();
                    assert_eq!(beat.to_text().unwrap(), r#"{"type":"keepalive"}"#);
                    "heartbeat_timeout"
                } else {
                    "error:handshake_response_timeout"
                };
                tokio::time::pause();
                let seconds = if connected {
                    HEARTBEAT_TIMEOUT_SECS + HEARTBEAT_INTERVAL_SECS
                } else {
                    10
                };
                tokio::time::advance(Duration::from_secs(seconds)).await;
                tokio::time::resume();
                expect_close(&mut ws, CloseCode::Library(4000), reason).await;
            };
            let client = run_one_session(
                &url,
                "fixture",
                "fixture-secret",
                &host,
                "test",
                std::future::pending(),
            );
            let (result, ()) = tokio::join!(client, server);
            assert!(result.is_err());
        }
    }

    #[test]
    fn parse_standard_loom_link() {
        let (host, being, token) = parse_loom_link(
            "https://echo.beings.town/hex/?token=abc123"
        ).unwrap();
        assert_eq!(host, "echo.beings.town");
        assert_eq!(being, "hex");
        assert_eq!(token, "abc123");
    }

    #[test]
    fn parse_loom_link_with_port() {
        let (host, being, token) = parse_loom_link(
            "https://echo.beings.town:8443/hex/?token=abc123"
        ).unwrap();
        assert_eq!(host, "echo.beings.town:8443");
        assert_eq!(being, "hex");
        assert_eq!(token, "abc123");
    }

    #[test]
    fn parse_loom_link_no_trailing_slash() {
        let (host, being, token) = parse_loom_link(
            "https://echo.beings.town/hex?token=abc123"
        ).unwrap();
        assert_eq!(host, "echo.beings.town");
        assert_eq!(being, "hex");
        assert_eq!(token, "abc123");
    }

    #[test]
    fn parse_loom_link_missing_token() {
        assert!(parse_loom_link("https://echo.beings.town/hex/").is_err());
    }

    #[test]
    fn parse_loom_link_missing_being() {
        assert!(parse_loom_link("https://echo.beings.town/?token=abc").is_err());
    }

    #[test]
    fn parse_loom_link_http() {
        let (host, being, token) = parse_loom_link(
            "http://localhost:3100/alice/?token=test"
        ).unwrap();
        assert_eq!(host, "localhost:3100");
        assert_eq!(being, "alice");
        assert_eq!(token, "test");
    }

    #[test]
    fn derive_relay_url_https() {
        let url = derive_relay_url("echo.beings.town", "Ab9");
        assert_eq!(url, "wss://echo.beings.town/_relay");
    }

    #[test]
    fn derive_relay_url_localhost() {
        let url = derive_relay_url("localhost:3100", "Ab9");
        assert_eq!(url, "ws://localhost:3100/_relay");
    }

    #[test]
    fn localhost_prefix_does_not_disable_tls_for_remote_hosts() {
        for host in ["localhost.example.com:443", "127.example.com", "127.0.0.1.example.com"] {
            assert_eq!(derive_relay_url(host, "Ab9"), format!("wss://{host}/_relay"));
        }
        assert!(is_loopback_host("127.0.0.1:3100"));
        assert!(is_loopback_host("[::1]:3100"));
    }

    #[test]
    fn relay_handshake_json_shape() {
        let v = relay_handshake_json("being1", "tok", "my-laptop");
        assert_eq!(v["being_id"], "being1");
        assert_eq!(v["loom_token"], "tok");
        assert_eq!(v["portal_name"], "my-laptop");
    }

    #[test]
    fn handshake_response_negotiates_text_keepalive() {
        let response: HandshakeResponse = serde_json::from_str(
            r#"{"ok":true,"being_id":"being1","relay_keepalive":"text-v1"}"#,
        )
        .unwrap();

        assert!(response.ok);
        assert_eq!(response.relay_keepalive.as_deref(), Some("text-v1"));
    }

    #[test]
    fn next_backoff_doubles_and_caps() {
        assert_eq!(next_backoff(Duration::from_secs(2)), Duration::from_secs(4));
        assert_eq!(next_backoff(Duration::from_secs(16)), Duration::from_secs(30));
        assert_eq!(next_backoff(Duration::from_secs(30)), Duration::from_secs(30));
    }

    #[test]
    fn next_backoff_never_below_floor() {
        assert_eq!(next_backoff(Duration::from_secs(0)), Duration::from_secs(2));
    }

    #[test]
    fn backoff_sleep_applies_jitter_within_bounds() {
        let b = Duration::from_secs(10);
        assert_eq!(backoff_sleep_ms(b, 0.0), 10_000);
        assert_eq!(backoff_sleep_ms(b, 0.3), 13_000);
        assert_eq!(backoff_sleep_ms(b, -0.3), 7_000);
    }

    #[test]
    fn backoff_sleep_clamps_to_one_second() {
        // 2s backoff with max negative jitter is 1.4s; a degenerate 1s backoff
        // with negative jitter must still floor at 1s.
        assert_eq!(backoff_sleep_ms(Duration::from_secs(2), -0.3), 1_400);
        assert_eq!(backoff_sleep_ms(Duration::from_secs(1), -0.3), 1_000);
    }

    #[test]
    fn jitter_ratio_stays_in_range() {
        for _ in 0..100 {
            let r = jitter_ratio();
            assert!((-0.3..0.3).contains(&r), "jitter out of range: {r}");
        }
    }

    #[test]
    fn handshake_response_without_capability_uses_fallback() {
        let response: HandshakeResponse =
            serde_json::from_str(r#"{"ok":true,"being_id":"being1"}"#).unwrap();

        assert!(response.ok);
        assert_eq!(response.relay_keepalive, None);
    }
}
