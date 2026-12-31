//! Shared Heart callback pipeline.
//!
//! One place for the "Portal finished something the being asked for, wake them
//! up" path: caps, retry policy, URL redaction and the HTTP client. Both
//! [`ProcessManager`](crate::process_manager::ProcessManager) (background
//! `portal_exec`) and [`SubagentManager`](crate::subagent::SubagentManager)
//! share the envelope. Managed Work records each attempt before transmission.

use crate::relay_client::RelayAuth;
use crate::tools::text::OutputEncoding;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time;
use tracing::{debug, info, warn};

/// Tail of the output ring buffer attached to a callback payload.
/// 200KB leaves ~56KB of headroom for the other payload fields (cap 256KB).
pub const CALLBACK_OUTPUT_MAX_BYTES: usize = 200 * 1024;
/// Hard cap on the serialized callback payload.
pub const CALLBACK_PAYLOAD_MAX_BYTES: usize = 256 * 1024;
/// The command/brief is being-supplied and otherwise unbounded; keep it from
/// eating the payload budget that the output tail is sized against.
pub const CALLBACK_COMMAND_MAX_BYTES: usize = 4096;
/// 1 initial attempt + 2 retries.
const CALLBACK_ATTEMPTS: usize = 3;
/// Backoff before retry N (index 0 = before the 2nd attempt).
const CALLBACK_BACKOFF: [Duration; CALLBACK_ATTEMPTS - 1] =
    [Duration::from_secs(2), Duration::from_secs(4)];
const CALLBACK_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const CALLBACK_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Both direct and Work completions wake SBS with an address and a result lookup.
pub(crate) fn sbs_handoff(scene: Option<&str>, lookup: &str) -> String {
    scene.map(|scene| format!("\nSBS: read the outcome with {lookup}. Report the verified answer, deliverables or blocker once to the user in originating scene {scene}. The dispatch receipt only acknowledged acceptance.")).unwrap_or_default()
}

/// Where finished work is reported (Heart's `POST /api/callback`).
/// Present only in `--connect` mode; `None` means standalone (no callback).
#[derive(Clone)]
pub struct CallbackConfig {
    pub url: String,
    auth: RelayAuth,
    pub portal_name: String,
    pub client: reqwest::Client,
    desktop: Option<Arc<dyn crate::tools::client::ClientHandler>>,
}

/// Shared, cloneable handle to the callback configuration.
///
/// Constructed once in `main`/`ToolHost` and handed to every manager that can
/// finish work asynchronously. `set()` is called after the Loom link is parsed;
/// before that every `deliver_detached` is a no-op (standalone mode).
#[derive(Clone, Default)]
pub struct HeartCallback {
    config: Arc<Mutex<Option<CallbackConfig>>>,
}

impl HeartCallback {
    pub fn new() -> Self {
        Self {
            config: Arc::new(Mutex::new(None)),
        }
    }

    /// Enable async callbacks: finished work POSTs its result to `url`.
    /// Called from `--connect` mode before the relay handshake. Without it,
    /// tasks finish silently.
    pub fn set(&self, url: String, token: String, portal_name: String) {
        self.configure(url, RelayAuth::Loom(token), portal_name, None);
    }

    pub(crate) fn configure(
        &self,
        url: String,
        auth: RelayAuth,
        portal_name: String,
        desktop: Option<Arc<dyn crate::tools::client::ClientHandler>>,
    ) {
        let builder = reqwest::Client::builder();
        let builder = if desktop.is_some() || matches!(auth, RelayAuth::Header(_)) {
            builder.redirect(reqwest::redirect::Policy::none()).retry(reqwest::retry::never())
        } else {
            builder
        };
        let client = match builder
            .timeout(CALLBACK_HTTP_TIMEOUT)
            .connect_timeout(CALLBACK_CONNECT_TIMEOUT)
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                warn!("failed to build callback HTTP client: {e}; async callbacks disabled");
                return;
            }
        };
        info!("async callback enabled → {}", redact_url(&url));
        match self.config.lock() {
            Ok(mut guard) => {
                *guard = Some(CallbackConfig {
                    url,
                    auth,
                    portal_name,
                    desktop,
                    client,
                });
            }
            Err(e) => warn!("callback config lock poisoned: {e}; async callbacks disabled"),
        }
    }

    pub fn config(&self) -> Option<CallbackConfig> {
        self.config.lock().ok().and_then(|g| g.clone())
    }

    /// Portal name as reported to Heart; `None` until `set()` has run.
    pub fn portal_name(&self) -> Option<String> {
        self.config().map(|c| c.portal_name)
    }

    pub fn is_configured(&self) -> bool {
        self.config().is_some()
    }

    /// Fire-and-forget delivery. Returns immediately; a lost callback is a
    /// WARN, never a Portal failure. No-op when unconfigured.
    pub fn deliver_detached(&self, task_id: String, payload: Value) {
        let Some(cfg) = self.config() else {
            debug!("no callback configured; dropping result for {task_id}");
            return;
        };
        tokio::spawn(async move {
            if cfg.submit(task_id.clone(), payload, false).await != Receipt::Accepted {
                warn!(%task_id, "Background result notification was not confirmed");
            }
        });
    }
}

/// Last `max` bytes of `data` (tail — the interesting end of a build/test log).
pub fn tail(data: &[u8], max: usize) -> &[u8] {
    let mut start = data.len().saturating_sub(max);
    while start < data.len() && data[start] & 0xc0 == 0x80 {
        start += 1;
    }
    &data[start..]
}

/// Head of `s` capped at `max` bytes, never splitting a UTF-8 char.
pub fn clamp_str(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…[truncated]", &s[..end])
}

/// Tail of `s` capped at `max` bytes, never splitting a UTF-8 char.
/// Used for partial results, where the end is the interesting part.
pub fn clamp_str_tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut start = s.len() - max;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    format!("…[truncated]{}", &s[start..])
}

/// Bound the serialized envelope, including escape sequences in the output.
pub fn fit_payload(build: impl Fn(usize) -> Value) -> Value {
    let mut budget = CALLBACK_OUTPUT_MAX_BYTES;
    loop {
        let payload = build(budget);
        let size = serde_json::to_vec(&payload).expect("JSON value").len();
        if size <= CALLBACK_PAYLOAD_MAX_BYTES || budget == 0 { return payload; }
        budget /= 2;
    }
}

/// Retry 5xx (Heart restarting / proxy hiccup); never retry 4xx (401, 413, …).
pub fn should_retry_status(status: u16) -> bool {
    status >= 500
}

/// Retry transport failures that a later attempt may survive.
pub fn should_retry_error(err: &reqwest::Error) -> bool {
    // The peer can accept the body and close before sending its HTTP response.
    err.is_connect() || err.is_timeout() || err.is_request()
}

/// Strip the query string so a token can never reach the logs.
pub fn redact_url(url: &str) -> String {
    match url.split_once('?') {
        Some((base, _)) => format!("{base}?<redacted>"),
        None => url.to_string(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Receipt {
    Accepted,
    Rejected,
    Unknown,
}

impl CallbackConfig {
    pub(crate) async fn submit(self, id: String, payload: Value, check_only: bool) -> Receipt {
        // Older desktop clients do not provide a managed permission subject.
        // Keep their desktop HTTP policy, and never bypass an existing store.
        if let Some(store) = self.desktop.as_ref().and_then(|handler| handler.permissions()) {
            return store.callback(&self, &id, &payload, check_only).await.unwrap_or_else(|error| {
                warn!(%error, "Could not record the managed callback");
                Receipt::Unknown
            });
        }
        deliver_callback(self, id, payload).await
    }

    pub(crate) async fn post(&self, body: Vec<u8>) -> reqwest::Result<reqwest::Response> {
        let request = match &self.auth {
            RelayAuth::Loom(token) => self.client.post(format!("{}?token={token}", self.url)),
            RelayAuth::Header(secret) => self.client.post(&self.url).header("X-Relay-Secret", secret),
        };
        request
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
    }
}

/// POST the payload, retrying per PRD §3.
/// Never returns an error: a lost callback is a WARN, not a Portal failure
/// (the being can still poll).
async fn deliver_callback(cfg: CallbackConfig, task_id: String, payload: Value) -> Receipt {
    let body = match serde_json::to_vec(&payload) {
        Ok(body) if body.len() <= CALLBACK_PAYLOAD_MAX_BYTES => body,
        _ => {
            warn!("callback payload exceeds the wire cap for task {task_id}");
            return Receipt::Rejected;
        }
    };
    let mut outcome = Receipt::Unknown;
    let mut last_err = String::from("no attempt made");
    let started = time::Instant::now();
    for attempt in 0..CALLBACK_ATTEMPTS {
        if attempt > 0 {
            time::sleep(CALLBACK_BACKOFF[attempt - 1]).await;
        }
        match cfg.post(body.clone()).await {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    info!(%task_id, %status, attempt = attempt + 1, elapsed_ms = started.elapsed().as_millis() as u64, "Heart accepted callback");
                    return Receipt::Accepted;
                }
                last_err = format!("HTTP {status}");
                if !should_retry_status(status.as_u16()) {
                    // The desktop retries temporary refusals with the same event ID.
                    if status.is_client_error() && !matches!(status,
                        reqwest::StatusCode::REQUEST_TIMEOUT | reqwest::StatusCode::CONFLICT |
                        reqwest::StatusCode::TOO_MANY_REQUESTS) {
                        outcome = Receipt::Rejected;
                    }
                    break;
                }
            }
            Err(e) => {
                let retry = should_retry_error(&e);
                last_err = e.without_url().to_string();
                if !retry {
                    break;
                }
            }
        }
    }
    warn!(
        "callback delivery failed for task {} to {}: {}",
        task_id,
        redact_url(&cfg.url),
        last_err
    );
    outcome
}

// ── portal_exec (background) payload ────────────────────────────────

/// A finished background session, as reported to Heart.
#[derive(Clone, Debug)]
pub struct CallbackTask {
    pub scene_id: Option<String>,
    pub session_id: String,
    pub command: String,
    pub workdir: String,
    pub exit_code: i32,
    pub elapsed_secs: u64,
    pub output_encoding: OutputEncoding,
}

pub(crate) fn payload_with_tail(
    task: &CallbackTask,
    portal_name: &str,
    data: &[u8],
    total_output_bytes: u64,
    max_output: usize,
) -> Value {
    let slice = tail(data, max_output);
    let truncated = (slice.len() as u64) < total_output_bytes;
    let command = clamp_str(&task.command, CALLBACK_COMMAND_MAX_BYTES);
    let mut payload = serde_json::json!({
        "source": "portal",
        "task_id": task.session_id,
        "summary": format!(
            "portal_exec {} completed: '{}' (exit {}). Verify result.output and result.truncated before reporting completion.",
            task.session_id, command, task.exit_code
        ),
        "result": {
            "session_id": task.session_id,
            "exit_code": task.exit_code,
            "output": String::from_utf8_lossy(slice),
            "output_encoding": task.output_encoding.as_str(),
            "command": command,
            "workdir": task.workdir,
            "elapsed_secs": task.elapsed_secs,
            "portal_name": portal_name,
            "truncated": truncated,
            "total_output_bytes": total_output_bytes,
        }
    });
    if let Some(scene) = &task.scene_id {
        payload["scene_id"] = Value::String(scene.clone());
        payload["result"]["scene_id"] = Value::String(scene.clone());
    }
    payload
}

/// Build the `POST /api/callback` body. Output is the *tail* of the ring buffer;
/// if JSON escaping still blows past the payload cap, fall back to a shorter tail.
pub fn build_callback_payload(
    task: &CallbackTask,
    portal_name: &str,
    data: &[u8],
    total_output_bytes: u64,
) -> Value {
    fit_payload(|max_output| payload_with_tail(task, portal_name, data, total_output_bytes, max_output))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_task() -> CallbackTask {
        CallbackTask {
            scene_id: None,
            session_id: "sess_abc".to_string(),
            command: "make test".to_string(),
            workdir: "/home/alice/project".to_string(),
            exit_code: 0,
            elapsed_secs: 42,
            output_encoding: OutputEncoding::Utf8,
        }
    }

    #[test]
    fn callback_payload_has_prd_shape() {
        let task = sample_task();
        let v = build_callback_payload(&task, "alice-laptop", b"hello", 5);

        assert_eq!(v["source"], "portal");
        assert_eq!(v["task_id"], "sess_abc");
        assert!(v["summary"].as_str().unwrap().contains("sess_abc completed: 'make test' (exit 0)"));
        assert!(v.get("scene_id").is_none());
        assert_eq!(v["result"]["session_id"], "sess_abc");
        assert_eq!(v["result"]["exit_code"], 0);
        assert_eq!(v["result"]["output"], "hello");
        assert_eq!(v["result"]["output_encoding"], "utf8");
        assert_eq!(v["result"]["command"], "make test");
        assert_eq!(v["result"]["workdir"], "/home/alice/project");
        assert_eq!(v["result"]["elapsed_secs"], 42);
        assert_eq!(v["result"]["portal_name"], "alice-laptop");
        assert_eq!(v["result"]["truncated"], false);
        assert_eq!(v["result"]["total_output_bytes"], 5);
    }

    #[test]
    fn callback_payload_takes_tail_and_marks_truncated() {
        let task = sample_task();
        let mut data = vec![b'a'; CALLBACK_OUTPUT_MAX_BYTES];
        data.extend_from_slice(b"THE_END");
        let total = data.len() as u64;

        let v = build_callback_payload(&task, "p", &data, total);
        let out = v["result"]["output"].as_str().unwrap();

        assert_eq!(out.len(), CALLBACK_OUTPUT_MAX_BYTES);
        assert!(out.ends_with("THE_END"), "tail must be kept, not the head");
        assert_eq!(v["result"]["truncated"], true);
        assert_eq!(v["result"]["total_output_bytes"], total);
    }

    #[test]
    fn callback_payload_truncated_when_ring_dropped_bytes() {
        let task = sample_task();
        // Ring buffer holds 5 bytes but 1000 were written overall.
        let v = build_callback_payload(&task, "p", b"tail!", 1000);
        assert_eq!(v["result"]["truncated"], true);
        assert_eq!(v["result"]["total_output_bytes"], 1000);
    }

    #[test]
    fn callback_payload_falls_back_when_escaping_blows_the_cap() {
        let task = sample_task();
        // Every byte escapes to 6 chars (\u00XX) — 200KB tail would be ~1.2MB.
        let data = vec![0x01u8; CALLBACK_OUTPUT_MAX_BYTES + 10];
        let v = build_callback_payload(&task, "p", &data, data.len() as u64);
        let out = v["result"]["output"].as_str().unwrap();
        assert!(!out.is_empty());
        assert!(serde_json::to_vec(&v).unwrap().len() <= CALLBACK_PAYLOAD_MAX_BYTES);
    }

    #[test]
    fn callback_payload_cap_preserves_utf8_tail_and_exit_code() {
        for prefix in ["\u{1}", "\\", "\"", "中"] {
            let data = format!("{}最后一行", prefix.repeat(CALLBACK_OUTPUT_MAX_BYTES));
            let mut task = sample_task(); task.exit_code = 7;
            let payload = build_callback_payload(&task, "p", data.as_bytes(), data.len() as u64);
            assert!(serde_json::to_vec(&payload).unwrap().len() <= CALLBACK_PAYLOAD_MAX_BYTES);
            assert!(payload["result"]["output"].as_str().unwrap().ends_with("最后一行"));
            assert_eq!(payload["result"]["exit_code"], 7);
            assert_eq!(payload["result"]["truncated"], true);
            assert_eq!(payload["result"]["total_output_bytes"], data.len());
        }
    }

    #[tokio::test]
    async fn oversized_metadata_is_rejected_before_http_delivery() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = CallbackConfig { url: format!("http://{}/api/callback", listener.local_addr().unwrap()),
            auth: RelayAuth::Loom("test".into()), portal_name: "p".into(), desktop: None, client: reqwest::Client::new() };
        let payload = fit_payload(|_| serde_json::json!({"metadata": "x".repeat(CALLBACK_PAYLOAD_MAX_BYTES)}));
        assert_eq!(deliver_callback(cfg, "test".into(), payload).await, Receipt::Rejected);
        assert!(time::timeout(Duration::from_millis(50), listener.accept()).await.is_err());
    }

    #[tokio::test]
    async fn desktop_callback_keeps_the_secret_out_of_urls_and_refuses_redirects() {
        use axum::{body::Bytes, http::{HeaderMap, StatusCode, Uri}, routing::post, Router};
        let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new().route("/Ab9/api/callback", post(move |uri: Uri, headers: HeaderMap, body: Bytes| async move {
            tx.send((uri, headers, body)).unwrap();
            (StatusCode::TEMPORARY_REDIRECT, [("Location", "/other")])
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/Ab9/api/callback", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let callback = HeartCallback::new();
        let relay = crate::relay_client::Connection::desktop(
            "https://echo.beings.town/Ab9/", None, None, &b"fixture+/#?&=~\n"[..],
        ).unwrap();
        // Even without the optional desktop command channel the header must stay on this request.
        callback.configure(endpoint.clone(), relay.auth, "test".into(), None);
        let config = callback.config().unwrap();
        let response = config.post(b"{}".to_vec()).await.unwrap();
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        let (uri, headers, body) = requests.recv().await.unwrap();
        assert_eq!(uri, "/Ab9/api/callback");
        assert_eq!(headers["X-Relay-Secret"], "fixture+/#?&=~");
        assert_eq!(headers["Content-Type"], "application/json");
        assert_eq!(body, "{}");

        callback.set(endpoint, "legacy".into(), "test".into());
        callback.config().unwrap().post(b"{}".to_vec()).await.unwrap();
        let (uri, headers, _) = requests.recv().await.unwrap();
        assert_eq!(uri, "/Ab9/api/callback?token=legacy");
        assert!(!headers.contains_key("X-Relay-Secret"));
        server.abort();
    }

    #[tokio::test]
    async fn desktop_without_a_permission_store_preserves_callback_receipts() {
        use axum::{http::StatusCode, routing::post, Router};
        let app = Router::new()
            .route("/ok", post(|| async { StatusCode::ACCEPTED }))
            .route("/busy", post(|| async { StatusCode::TOO_MANY_REQUESTS }))
            .route("/denied", post(|| async { StatusCode::FORBIDDEN }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let handler = Arc::new(crate::tools::client::DesktopClientHandler {
            permissions: None,
            file: "client.json".into(),
            endpoint: endpoint.clone(),
        });
        let callback = HeartCallback::new();
        for (path, expected) in [
            ("ok", Receipt::Accepted),
            ("busy", Receipt::Unknown),
            ("denied", Receipt::Rejected),
        ] {
            callback.configure(format!("{endpoint}/{path}"), RelayAuth::Loom("fixture".into()), "test".into(), Some(handler.clone()));
            let config = callback.config().unwrap();
            let receipt = config.submit(path.into(), serde_json::json!({"task_id":path}), false).await;
            assert_eq!(receipt, expected, "{path}");
        }
        server.abort();
    }

    #[test]
    fn callback_payload_clamps_a_huge_command() {
        let mut task = sample_task();
        task.command = "é".repeat(10_000); // multi-byte: must not split a char
        let v = build_callback_payload(&task, "p", b"", 0);
        let cmd = v["result"]["command"].as_str().unwrap();
        assert!(cmd.len() < CALLBACK_COMMAND_MAX_BYTES + 32);
        assert!(cmd.ends_with("…[truncated]"));
        assert!(serde_json::to_vec(&v).unwrap().len() <= CALLBACK_PAYLOAD_MAX_BYTES);
    }

    #[test]
    fn clamp_str_tail_keeps_the_end_on_char_boundary() {
        let s = "é".repeat(100); // 200 bytes
        let out = clamp_str_tail(&s, 51);
        assert!(out.starts_with("…[truncated]"));
        assert!(out.len() <= "…[truncated]".len() + 51);
        assert!(out.ends_with('é'));
        assert_eq!(clamp_str_tail("short", 100), "short");
    }

    #[test]
    fn retry_only_on_5xx() {
        assert!(should_retry_status(500));
        assert!(should_retry_status(503));
        assert!(!should_retry_status(200));
        assert!(!should_retry_status(401));
        assert!(!should_retry_status(413));
        assert!(!should_retry_status(404));
    }

    #[test]
    fn redact_url_strips_query() {
        assert_eq!(
            redact_url("https://echo.beings.town/alice/api/callback?token=secret"),
            "https://echo.beings.town/alice/api/callback?<redacted>"
        );
        assert_eq!(
            redact_url("https://echo.beings.town/alice/api/callback"),
            "https://echo.beings.town/alice/api/callback"
        );
    }

    #[test]
    fn unconfigured_callback_is_a_noop() {
        let cb = HeartCallback::new();
        assert!(!cb.is_configured());
        assert!(cb.config().is_none());
        assert!(cb.portal_name().is_none());
    }
}
