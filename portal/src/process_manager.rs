//! Background process manager for portal_exec (background) + portal_process tools.

use crate::config::PortalConfig;
use crate::exec_policy::{validate_exec_allowlist, ExecShell};
use crate::heart_callback::{
    build_callback_payload, CallbackTask, HeartCallback, CALLBACK_OUTPUT_MAX_BYTES,
};
use crate::shutdown_sessions::{self, ShutdownSessions, StoppedSession};
use crate::tools::text::{OutputDecoder, OutputEncoding};
use anyhow::Result;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::ChildStdin;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::time;
use tracing::{debug, warn};

const DEFAULT_MAX_SESSIONS: usize = 10;
const DEFAULT_MAX_OUTPUT_BYTES: usize = 1024 * 1024;
#[cfg(unix)]
const KILL_GRACE: Duration = Duration::from_secs(5);
const EXIT_RETENTION: Duration = Duration::from_secs(5 * 60);
/// Long-poll cap: prevents MCP clients from holding connections indefinitely.
pub const MAX_POLL_TIMEOUT_MS: u64 = 300_000;
/// Single stdin write cap (interactive prompts).
pub const MAX_STDIN_WRITE_BYTES: usize = 256 * 1024;
/// Session ids are `sess_` + UUID; reject oversized / odd keys.
pub const MAX_SESSION_ID_BYTES: usize = 128;

/// Bound the wait when descendants retain the exited process's pipe handles.
const OUTPUT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

pub struct ProcessManager {
    sessions: Arc<AsyncMutex<HashMap<String, ManagedProcess>>>,
    max_sessions: usize,
    max_output_bytes: usize,
    callback: HeartCallback,
    /// Where the sessions a shutdown stops are written down for the being (`shutdown_sessions`). The manager
    /// Heart's own calls go to has one; without one nothing is written.
    stopped: Option<ShutdownSessions>,
}

pub struct ManagedProcess {
    pub session_id: String,
    pub pid: u32,
    pub command: String,
    pub workdir: String,
    /// The scene the call that started the session named, if it named one.
    pub scene_id: Option<String>,
    pub started_at: tokio::time::Instant,
    pub started_ms: u64,
    /// Separate from the session map so a blocked stdin write cannot prevent
    /// polling or termination of the same process.
    pub stdin: Arc<AsyncMutex<Option<ChildStdin>>>,
    /// Owns the whole process range (POSIX process group / Windows Job).
    pub(crate) owner: Arc<crate::mcp::ProcessOwner>,
    pub output: Arc<AsyncMutex<OutputBuffer>>,
    pub status: Arc<AsyncMutex<ProcessStatus>>,
    pub output_encoding: OutputEncoding,
    #[cfg(windows)]
    sandboxed: bool,
    /// Set before we signal the process; suppresses the exit callback so
    /// `portal_process kill` and Portal shutdown never wake the being.
    pub(crate) killed: Arc<AtomicBool>,
    pub(crate) notify: Arc<Notify>,
    pub(crate) exited_at: Option<tokio::time::Instant>,
}

pub struct OutputBuffer {
    /// Normalized UTF-8, always beginning and ending on character boundaries.
    pub data: Vec<u8>,
    pub max_bytes: usize,
    total_written: u64,
    /// Last time stdout/stderr delivered bytes (spawn time until first byte).
    last_output_at: time::Instant,
}

impl OutputBuffer {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            data: Vec::new(),
            max_bytes,
            total_written: 0,
            last_output_at: time::Instant::now(),
        }
    }

    pub fn total_written(&self) -> u64 {
        self.total_written
    }

    /// Seconds since last captured output (or since buffer creation if none yet).
    pub fn idle_s(&self) -> u64 {
        self.last_output_at.elapsed().as_secs()
    }

    pub fn append(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        self.last_output_at = time::Instant::now();
        self.total_written += chunk.len() as u64;
        self.data.extend_from_slice(chunk.as_bytes());
        if self.data.len() > self.max_bytes {
            let mut drop = self.data.len() - self.max_bytes;
            while !self.is_char_boundary(drop) {
                drop += 1;
            }
            self.data.drain(..drop);
        }
    }

    fn is_char_boundary(&self, index: usize) -> bool {
        index == self.data.len() || self.data[index] & 0xc0 != 0x80
    }

    /// Returns bytes from logical `offset` to current end, whether data was dropped before `offset`, and `total_written`.
    pub fn bytes_since(&self, offset: u64) -> Result<(Vec<u8>, bool, u64)> {
        let start_offset = self.total_written.saturating_sub(self.data.len() as u64);
        let truncated = offset < start_offset;
        let from = offset.max(start_offset);
        if from >= self.total_written || self.data.is_empty() {
            return Ok((vec![], truncated, self.total_written));
        }
        let start_idx = (from - start_offset) as usize;
        anyhow::ensure!(
            self.is_char_boundary(start_idx),
            "offset must be a UTF-8 character boundary; use next_offset from the previous response"
        );
        Ok((
            self.data[start_idx..].to_vec(),
            truncated,
            self.total_written,
        ))
    }

    /// Last `max` retained bytes plus the monotonic total — the shape both
    /// callback builders want (`crate::heart_callback`).
    pub fn snapshot_tail(&self, max: usize) -> (Vec<u8>, u64) {
        let mut from = self.data.len().saturating_sub(max);
        while !self.is_char_boundary(from) {
            from += 1;
        }
        (self.data[from..].to_vec(), self.total_written)
    }

    pub fn bytes_range(&self, offset: u64, limit: usize) -> Result<(Vec<u8>, u64)> {
        anyhow::ensure!(limit > 0, "limit must be positive");
        let start_offset = self.total_written.saturating_sub(self.data.len() as u64);
        let from = offset.max(start_offset);
        if from >= self.total_written || self.data.is_empty() {
            return Ok((vec![], self.total_written));
        }
        let start_idx = (from - start_offset) as usize;
        anyhow::ensure!(
            self.is_char_boundary(start_idx),
            "offset must be a UTF-8 character boundary; use next_offset from the previous response"
        );
        let mut end = start_idx.saturating_add(limit).min(self.data.len());
        while !self.is_char_boundary(end) {
            end -= 1;
        }
        anyhow::ensure!(
            end > start_idx,
            "limit is too small for the next UTF-8 character; use at least 4 bytes"
        );
        let next_offset = start_offset + end as u64;
        Ok((self.data[start_idx..end].to_vec(), next_offset))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessStatus {
    Running,
    Exited(i32),
}

#[derive(Clone, Debug)]
pub struct SessionInfo {
    pub session_id: String,
    pub pid: u32,
    pub command: String,
    pub status: ProcessStatus,
    pub uptime_s: u64,
    /// Seconds since last stdout/stderr chunk (sensory: silence vs progress).
    pub idle_s: u64,
    /// Total normalized UTF-8 bytes (may exceed ring size; monotonic).
    pub total_output_bytes: u64,
    pub output_encoding: OutputEncoding,
}

#[derive(Clone, Debug)]
pub struct PollResult {
    pub output: Vec<u8>,
    pub next_offset: u64,
    pub truncated: bool,
    pub status: ProcessStatus,
    pub idle_s: u64,
    pub total_output_bytes: u64,
    pub output_encoding: OutputEncoding,
}

#[derive(Clone, Debug)]
pub struct LogResult {
    pub output: Vec<u8>,
    pub next_offset: u64,
    pub truncated: bool,
    pub status: ProcessStatus,
    pub idle_s: u64,
    pub total_output_bytes: u64,
    pub output_encoding: OutputEncoding,
}

pub fn validate_session_id(session_id: &str) -> Result<()> {
    if session_id.is_empty() || session_id.len() > MAX_SESSION_ID_BYTES {
        anyhow::bail!("Invalid session_id");
    }
    if !session_id.starts_with("sess_") {
        anyhow::bail!("Invalid session_id");
    }
    Ok(())
}

async fn read_into_buffer<R: tokio::io::AsyncRead + Unpin>(
    mut stream: R,
    output: Arc<AsyncMutex<OutputBuffer>>,
    notify: Arc<Notify>,
    encoding: OutputEncoding,
) {
    let mut decoder = OutputDecoder::new(encoding);
    let mut buf = [0u8; 8192];
    loop {
        let n = match stream.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        let text = decoder.push(&buf[..n], false);
        let mut o = output.lock().await;
        o.last_output_at = time::Instant::now();
        o.append(&text);
        drop(o);
        notify.notify_waiters();
    }
    // EOF (or a read error) is final, even for an unterminated line or an
    // incomplete source character. Poll/log/callback all see this same text.
    let remaining = decoder.push(&[], true);
    output.lock().await.append(&remaining);
    notify.notify_waiters();
}

/// Exit code reported to Heart for a session deliberately killed via kill/kill_all.
///
/// POSIX convention: death by signal N is reported as 128+N (SIGKILL=9 -> 137);
/// Heart recognizes this range as a deliberate kill rather than an ordinary exit.
/// On Unix, signal deaths surface naturally via `ExitStatus::signal()`. On
/// Windows there is no signal channel -- `taskkill /F` terminates the process
/// with a plain exit code (1), indistinguishable from a natural exit -- so a
/// deliberate kill is rewritten to 128+9 using the killed flag, which kill()
/// sets before sending any signal.
const SIGKILL_EXIT_CODE: i32 = 128 + 9;

fn session_exit_code(status: Option<&std::process::ExitStatus>, killed: bool) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(s) = status {
            if let Some(sig) = s.signal() {
                return 128 + sig;
            }
            if let Some(c) = s.code() {
                // Exited on its own after our signal (e.g. it handles SIGTERM
                // and exits cleanly): still report a deliberate kill.
                return if killed { SIGKILL_EXIT_CODE } else { c };
            }
        }
        if killed { SIGKILL_EXIT_CODE } else { -1 }
    }
    #[cfg(not(unix))]
    {
        if killed {
            return SIGKILL_EXIT_CODE;
        }
        status.and_then(|s| s.code()).unwrap_or_else(|| {
            tracing::debug!("Process terminated by signal, no exit code available");
            -1
        })
    }
}

impl ProcessManager {
    /// `callback` is the Portal-wide [`HeartCallback`] handle, shared with
    /// `SubagentManager` so both deliver through one configured client.
    pub fn new(callback: HeartCallback) -> Self {
        Self {
            sessions: Arc::new(AsyncMutex::new(HashMap::new())),
            max_sessions: DEFAULT_MAX_SESSIONS,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            callback,
            stopped: None,
        }
    }

    /// A manager that writes the sessions a shutdown stops to `file`, and tells the being of them from there.
    pub fn recording_shutdowns(callback: HeartCallback, file: std::path::PathBuf) -> Self {
        Self { stopped: Some(ShutdownSessions::new(file)), ..Self::new(callback) }
    }

    #[cfg(test)]
    pub async fn spawn(
        &self,
        config: &PortalConfig,
        command: &str,
        workdir: &str,
        extra_env: &[(String, String)],
    ) -> Result<SessionInfo> {
        self.spawn_with_shell(
            config,
            command,
            workdir,
            extra_env,
            ExecShell::Default,
            OutputEncoding::Auto.for_shell(ExecShell::Default),
            None,
            None,
        )
        .await
    }

    /// `task` is the sub-agent task whose executor asked for the session through the tool bridge. The session's
    /// process group is then on the task's record until the session ends. A session Heart starts has none.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn spawn_with_shell(
        &self,
        config: &PortalConfig,
        command: &str,
        workdir: &str,
        extra_env: &[(String, String)],
        shell: ExecShell,
        output_encoding: OutputEncoding,
        task: Option<&crate::subagent::task_tools::TaskTools>,
        scene_id: Option<&str>,
    ) -> Result<SessionInfo> {
        validate_exec_allowlist(command, &config.security.exec_allowlist)?;

        let running = {
            let g = self.sessions.lock().await;
            let mut n = 0;
            for s in g.values() {
                if matches!(*s.status.lock().await, ProcessStatus::Running) {
                    n += 1;
                }
            }
            n
        };
        if running >= self.max_sessions {
            anyhow::bail!(
                "Maximum concurrent background sessions ({}) reached",
                self.max_sessions
            );
        }

        let session_id = format!("sess_{}", uuid::Uuid::new_v4());
        let output = Arc::new(AsyncMutex::new(OutputBuffer::new(self.max_output_bytes)));
        let status = Arc::new(AsyncMutex::new(ProcessStatus::Running));
        let notify = Arc::new(Notify::new());

        let mut cmd = crate::sandbox::shell_command(config, command, workdir, shell)?;
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }

        // The task's record says a process is being started before it is (`TaskTools::starting`).
        #[cfg(unix)]
        let mut recorded = match task {
            Some(task) => Some(task.starting().await),
            None => None,
        };
        #[cfg(not(unix))]
        let _ = task;
        let (mut child, process_owner) = crate::mcp::ProcessOwner::spawn_exec(&mut cmd)?;
        let process_owner = Arc::new(process_owner);
        #[cfg(unix)]
        if let Some(recorded) = recorded.as_mut() {
            recorded.started(process_owner.group()).await;
        }
        let pid = child.id().unwrap_or_else(|| {
            tracing::warn!("Failed to get child process ID");
            0
        });
        let stdin = Arc::new(AsyncMutex::new(child.stdin.take()));
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("stdout not piped"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow::anyhow!("stderr not piped"))?;

        let out_a = Arc::clone(&output);
        let n_a = Arc::clone(&notify);
        let stdout_reader = tokio::spawn(async move {
            read_into_buffer(stdout, out_a, n_a, output_encoding).await;
        });
        let out_b = Arc::clone(&output);
        let n_b = Arc::clone(&notify);
        let stderr_reader = tokio::spawn(async move {
            read_into_buffer(stderr, out_b, n_b, output_encoding).await;
        });

        let started_at = tokio::time::Instant::now();
        let killed = Arc::new(AtomicBool::new(false));

        // Register before the exit watcher runs, even for very short commands.
        let proc = ManagedProcess {
            session_id: session_id.clone(),
            pid,
            command: command.to_string(),
            workdir: workdir.to_string(),
            scene_id: scene_id.map(str::to_string),
            started_at,
            started_ms: crate::subagent::ledger::now_ms(),
            stdin: Arc::clone(&stdin),
            owner: Arc::clone(&process_owner),
            output: Arc::clone(&output),
            status: Arc::clone(&status),
            output_encoding,
            #[cfg(windows)]
            sandboxed: config.security.permission_mode != crate::config::PermissionMode::FullAccess,
            killed: Arc::clone(&killed),
            notify: Arc::clone(&notify),
            exited_at: None,
        };
        self.sessions.lock().await.insert(session_id.clone(), proc);

        let st_b = Arc::clone(&status);
        let n_exit = Arc::clone(&notify);
        let sessions_wait = Arc::clone(&self.sessions);
        let sid_wait = session_id.clone();
        let cmd_wait = command.to_string();
        let workdir_wait = workdir.to_string();
        let output_wait = Arc::clone(&output);
        let stdin_wait = Arc::clone(&stdin);
        let callback = self.callback.clone();
        let killed_wait = Arc::clone(&killed);
        let callback_output_encoding = output_encoding;
        tokio::spawn(async move {
            #[cfg(unix)]
            {
                let _ = process_owner.wait_unreaped().await;
                process_owner.terminate();
                // The session ended, by itself or killed: its group is off the task's record before the leader is reaped.
                if let Some(recorded) = recorded {
                    recorded.remove().await;
                }
            }
            let wait_status = child.wait().await.ok();
            #[cfg(windows)]
            process_owner.terminate();
            let killed = killed_wait.load(Ordering::SeqCst);
            let code = session_exit_code(wait_status.as_ref(), killed);
            let now = tokio::time::Instant::now();
            {
                let mut g = sessions_wait.lock().await;
                if let Some(p) = g.get_mut(&sid_wait) {
                    p.exited_at = Some(now);
                }
            }
            // EOF must flush both decoders before an ordinary exit is exposed
            // to poll/log, including standalone sessions without callbacks.
            if time::timeout(OUTPUT_DRAIN_TIMEOUT, async {
                let _ = stdout_reader.await;
                let _ = stderr_reader.await;
            })
            .await
            .is_err()
            {
                warn!(
                    "session {sid_wait}: output drain timed out; descendants may still hold pipes"
                );
            }
            // Release the write end once the child and its output have
            // settled. A concurrent writer gets an ordinary broken-pipe error
            // instead of keeping the session alive through a stale handle.
            stdin_wait.lock().await.take();
            let mut st = st_b.lock().await;
            *st = ProcessStatus::Exited(code);
            drop(st);

            // Pollers first: they are waiting on this notify right now.
            n_exit.notify_waiters();

            // kill / shutdown are deliberate — never wake the being for them.
            if killed_wait.load(Ordering::SeqCst) {
                debug!("session {sid_wait} was killed; skipping callback");
                return;
            }
            let Some(portal_name) = callback.portal_name() else {
                return;
            };

            let task = CallbackTask {
                session_id: sid_wait.clone(),
                command: cmd_wait,
                workdir: workdir_wait,
                exit_code: code,
                elapsed_secs: now.saturating_duration_since(started_at).as_secs(),
                output_encoding: callback_output_encoding,
            };
            // Detached: the exit watcher must never wait on the network.
            tokio::spawn(async move {
                // Only the tail can reach the payload; don't clone the ring.
                let (data, total) = {
                    let buf = output_wait.lock().await;
                    buf.snapshot_tail(CALLBACK_OUTPUT_MAX_BYTES)
                };
                let payload = build_callback_payload(&task, &portal_name, &data, total);
                callback.deliver_detached(task.session_id, payload);
            });
        });

        debug!(
            "spawned background session {} pid {} ({})",
            session_id, pid, command
        );

        Ok(SessionInfo {
            session_id,
            pid,
            command: command.to_string(),
            status: ProcessStatus::Running,
            uptime_s: 0,
            idle_s: 0,
            total_output_bytes: 0,
            output_encoding,
        })
    }

    pub async fn poll(
        &self,
        session_id: &str,
        offset: u64,
        timeout_ms: u64,
    ) -> Result<PollResult> {
        validate_session_id(session_id)?;
        let timeout_ms = timeout_ms.min(MAX_POLL_TIMEOUT_MS);
        let deadline = if timeout_ms > 0 {
            Some(time::Instant::now() + Duration::from_millis(timeout_ms))
        } else {
            None
        };

        loop {
            let (bytes, truncated, next, st, notify, idle_s, total_out, output_encoding) = {
                let guard = self.sessions.lock().await;
                let s = guard
                    .get(session_id)
                    .ok_or_else(|| anyhow::anyhow!("Unknown session: {}", session_id))?;
                let st = s.status.lock().await.clone();
                let (bytes, truncated, next, idle_s, total_out) = {
                    let buf = s.output.lock().await;
                    let (bytes, truncated, next) = buf.bytes_since(offset)?;
                    let idle_s = buf.idle_s();
                    let total_out = buf.total_written();
                    (bytes, truncated, next, idle_s, total_out)
                };
                let n = Arc::clone(&s.notify);
                (
                    bytes,
                    truncated,
                    next,
                    st,
                    n,
                    idle_s,
                    total_out,
                    s.output_encoding,
                )
            };

            if !bytes.is_empty() || matches!(st, ProcessStatus::Exited(_)) {
                return Ok(PollResult {
                    output: bytes,
                    next_offset: next,
                    truncated,
                    status: st,
                    idle_s,
                    total_output_bytes: total_out,
                    output_encoding,
                });
            }

            let Some(dl) = deadline else {
                return Ok(PollResult {
                    output: vec![],
                    next_offset: next,
                    truncated,
                    status: st,
                    idle_s,
                    total_output_bytes: total_out,
                    output_encoding,
                });
            };

            if time::Instant::now() >= dl {
                return Ok(PollResult {
                    output: vec![],
                    next_offset: next,
                    truncated,
                    status: st,
                    idle_s,
                    total_output_bytes: total_out,
                    output_encoding,
                });
            }

            let sleep = time::sleep_until(dl);
            tokio::select! {
                _ = notify.notified() => {}
                _ = sleep => {}
            }
        }
    }

    pub async fn log(&self, session_id: &str, offset: u64, limit: u64) -> Result<LogResult> {
        validate_session_id(session_id)?;
        let limit = limit.min(self.max_output_bytes as u64) as usize;
        let guard = self.sessions.lock().await;
        let s = guard
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("Unknown session: {}", session_id))?;
        let st = s.status.lock().await.clone();
        let (output, next_offset, truncated, idle_s, total_out) = {
            let buf = s.output.lock().await;
            let idle_s = buf.idle_s();
            let total_out = buf.total_written();
            let (output, next_offset) = buf.bytes_range(offset, limit)?;
            let start_offset = buf.total_written().saturating_sub(buf.data.len() as u64);
            let truncated = offset < start_offset;
            (output, next_offset, truncated, idle_s, total_out)
        };
        Ok(LogResult {
            output,
            next_offset,
            truncated,
            status: st,
            idle_s,
            total_output_bytes: total_out,
            output_encoding: s.output_encoding,
        })
    }

    pub async fn write_stdin(&self, session_id: &str, data: &[u8]) -> Result<()> {
        validate_session_id(session_id)?;
        if data.len() > MAX_STDIN_WRITE_BYTES {
            anyhow::bail!("stdin write exceeds max {} bytes", MAX_STDIN_WRITE_BYTES);
        }
        let stdin = {
            let guard = self.sessions.lock().await;
            let s = guard
                .get(session_id)
                .ok_or_else(|| anyhow::anyhow!("Unknown session: {}", session_id))?;
            if s.exited_at.is_some() || matches!(*s.status.lock().await, ProcessStatus::Exited(_)) {
                anyhow::bail!("Session has exited");
            }
            Arc::clone(&s.stdin)
        };
        let mut stdin = stdin.lock().await;
        let stdin = stdin
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("stdin not available for this session"))?;
        stdin.write_all(data).await?;
        stdin.flush().await?;
        Ok(())
    }

    pub async fn kill(&self, session_id: &str) -> Result<()> {
        validate_session_id(session_id)?;
        #[cfg(windows)]
        let sandboxed;
        let owner = {
            let guard = self.sessions.lock().await;
            let s = guard
                .get(session_id)
                .ok_or_else(|| anyhow::anyhow!("Unknown session: {}", session_id))?;
            // Set before any signal: the exit watcher may run the moment we signal.
            s.killed.store(true, Ordering::SeqCst);
            // Output may still be draining after child.wait() reaped the PID.
            // Never signal that PID again: it may already have been reused.
            if s.exited_at.is_some() || matches!(*s.status.lock().await, ProcessStatus::Exited(_)) {
                return Ok(());
            }
            anyhow::ensure!(s.pid != 0, "Cannot kill a session without a process ID");
            #[cfg(windows)]
            { sandboxed = s.sandboxed; }
            Arc::clone(&s.owner)
        };

        #[cfg(unix)]
        owner.signal(libc::SIGTERM);
        #[cfg(windows)]
        {
            if sandboxed {
                let pid = {
                    let guard = self.sessions.lock().await;
                    guard.get(session_id).map(|s| s.pid).unwrap_or(0)
                };
                if pid != 0 && crate::windows_sandbox::cancel(pid).await {
                    return Ok(());
                }
            }
            owner.terminate();
        }
        #[cfg(unix)]
        {
            // Do not sleep for the full grace period when the range has
            // already settled. This keeps cancellation responsive while
            // retaining the staged TERM -> KILL fallback for stubborn trees.
            let settled = time::timeout(KILL_GRACE, async {
                loop {
                    let running = {
                        let guard = self.sessions.lock().await;
                        if let Some(s) = guard.get(session_id) {
                            s.exited_at.is_none()
                                && matches!(*s.status.lock().await, ProcessStatus::Running)
                        } else {
                            false
                        }
                    };
                    if !running {
                        break;
                    }
                    time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .is_ok();
            if !settled {
                owner.terminate();
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            anyhow::bail!("kill is not supported on this platform");
        }

        Ok(())
    }

    pub async fn list(&self) -> Vec<SessionInfo> {
        let guard = self.sessions.lock().await;
        let mut out = Vec::new();
        for s in guard.values() {
            let st = s.status.lock().await.clone();
            let uptime_s = match &st {
                ProcessStatus::Running => s.started_at.elapsed().as_secs(),
                ProcessStatus::Exited(_) => s
                    .exited_at
                    .map(|ex| ex.saturating_duration_since(s.started_at).as_secs())
                    .unwrap_or(0),
            };
            let (idle_s, total_output_bytes) = {
                let buf = s.output.lock().await;
                (buf.idle_s(), buf.total_written())
            };
            out.push(SessionInfo {
                session_id: s.session_id.clone(),
                pid: s.pid,
                command: s.command.clone(),
                status: st,
                uptime_s,
                idle_s,
                total_output_bytes,
                output_encoding: s.output_encoding,
            });
        }
        out
    }

    pub async fn cleanup(&self) {
        let now = tokio::time::Instant::now();
        let keys: Vec<String> = {
            let guard = self.sessions.lock().await;
            guard.keys().cloned().collect()
        };
        for k in keys {
            let remove = {
                let guard = self.sessions.lock().await;
                let Some(p) = guard.get(&k) else {
                    continue;
                };
                let st = p.status.lock().await.clone();
                match st {
                    ProcessStatus::Running => false,
                    ProcessStatus::Exited(_) => {
                        if let Some(ex) = p.exited_at {
                            now.duration_since(ex) >= EXIT_RETENTION
                        } else {
                            false
                        }
                    }
                }
            };
            if remove {
                let mut guard = self.sessions.lock().await;
                guard.remove(&k);
            }
        }
    }

    /// Portal is shutting down: every session is killed, and none of them wakes the being by exiting.
    ///
    /// A session that was still running and would have woken the being when it ended is written down first
    /// (`shutdown_sessions`), so the next Portal can say what became of it. Not written down: one
    /// `portal_process kill` had already killed, which the being did itself, and any session where there is nobody
    /// to tell (no callback target).
    pub async fn kill_all(&self) {
        let mut stopped = Vec::new();
        let ids: Vec<String> = {
            let g = self.sessions.lock().await;
            let told = self.stopped.is_some() && self.callback.is_configured();
            // Mark everything up front so no session can fire a callback while
            // the concurrent termination pass is still collecting its range.
            for s in g.values() {
                let killed_before = s.killed.swap(true, Ordering::SeqCst);
                if !told || killed_before || !matches!(*s.status.lock().await, ProcessStatus::Running) {
                    continue;
                }
                let (output, total_output_bytes) = s.output.lock().await.snapshot_tail(shutdown_sessions::OUTPUT_MAX_BYTES);
                stopped.push(StoppedSession {
                    session_id: s.session_id.clone(),
                    command: shutdown_sessions::first_line(&s.command),
                    workdir: s.workdir.clone(),
                    scene_id: s.scene_id.clone(),
                    started_ms: s.started_ms,
                    stopped_ms: crate::subagent::ledger::now_ms(),
                    reason: shutdown_sessions::REASON.to_string(),
                    output: String::from_utf8_lossy(&output).into_owned(),
                    output_encoding: s.output_encoding.as_str().to_string(),
                    total_output_bytes,
                    exit_code: SIGKILL_EXIT_CODE,
                });
            }
            g.keys().cloned().collect()
        };
        // On disk before the first signal: a Portal that is killed while it waits for them has still said it.
        if let (Some(file), false) = (&self.stopped, stopped.is_empty()) {
            file.add(stopped).await;
        }
        futures_util::future::join_all(
            ids.into_iter()
                .map(|id| async move { self.kill(&id).await }),
        )
        .await;
    }

    /// Tells the being of the sessions an earlier Portal's shutdown stopped. Called once there is a callback
    /// target, when the tasks that Portal left are reconciled.
    ///
    /// Which sessions those are is read here, when Portal starts, and not when the returned future first runs:
    /// what this Portal's own shutdown writes down is for the next one to tell.
    pub fn tell_stopped_by_shutdown(self: &Arc<Self>) -> impl std::future::Future<Output = ()> + Send + 'static {
        let sessions = self.stopped.as_ref().map(ShutdownSessions::on_file).unwrap_or_default();
        let manager = Arc::clone(self);
        async move {
            if let Some(file) = &manager.stopped {
                file.tell(sessions, &manager.callback).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heart_callback::{payload_with_tail, tail};

    #[test]
    fn snapshot_tail_returns_last_bytes_and_total() {
        let mut b = OutputBuffer::new(10);
        b.append("0123456789ABCDE");
        let (tail, total) = b.snapshot_tail(4);
        assert_eq!(tail, b"BCDE");
        assert_eq!(total, 15);
        let (all, _) = b.snapshot_tail(1000);
        assert_eq!(all, b"56789ABCDE");
    }

    #[test]
    fn output_buffer_ring_and_offsets() {
        let mut b = OutputBuffer::new(10);
        b.append("0123456789");
        let (chunk, trunc, n) = b.bytes_since(0).unwrap();
        assert!(!trunc);
        assert_eq!(n, 10);
        assert_eq!(chunk, b"0123456789");

        b.append("ABCDE");
        assert_eq!(b.data.len(), 10);
        let (_, trunc, n2) = b.bytes_since(0).unwrap();
        assert!(trunc);
        assert_eq!(n2, 15);
        let (chunk2, _, _) = b.bytes_since(10).unwrap();
        assert_eq!(chunk2, b"ABCDE");

        let (range, next) = b.bytes_range(7, 3).unwrap();
        assert_eq!(range, b"789");
        assert_eq!(next, 10, "range cursor must not skip bytes after its limit");
    }

    #[test]
    fn output_ring_and_callback_tail_never_split_utf8() {
        let text = "a中🙂éz";
        for max in 0..=text.len() {
            let mut buffer = OutputBuffer::new(max);
            buffer.append("a中");
            buffer.append("🙂éz");
            let retained = std::str::from_utf8(&buffer.data).unwrap();
            assert!(text.ends_with(retained));
            assert!(buffer.data.len() <= max);
            assert_eq!(buffer.total_written(), text.len() as u64);
            let (bytes, truncated, next) = buffer.bytes_since(0).unwrap();
            assert_eq!(bytes, buffer.data);
            assert_eq!(truncated, max < text.len());
            assert_eq!(next, text.len() as u64);
            assert!(text.ends_with(std::str::from_utf8(tail(text.as_bytes(), max)).unwrap()));
        }
        let task = CallbackTask {
            session_id: "sess_abc".to_string(),
            command: "make test".to_string(),
            workdir: "/home/alice/project".to_string(),
            exit_code: 0,
            elapsed_secs: 42,
            output_encoding: OutputEncoding::Oem,
        };
        let payload = payload_with_tail(&task, "p", text.as_bytes(), text.len() as u64, 8);
        assert_eq!(
            payload["result"]["output"], "🙂éz",
            "normalized output must not be decoded twice"
        );
    }

    #[test]
    fn log_pagination_makes_progress_or_reports_an_invalid_boundary() {
        let mut buffer = OutputBuffer::new(64);
        buffer.append("中🙂z");
        assert!(buffer.bytes_range(0, 0).is_err());
        assert!(buffer.bytes_range(0, 2).is_err());
        assert!(buffer.bytes_range(1, 4).is_err());
        assert!(buffer.bytes_since(1).is_err());
        let (first, next) = buffer.bytes_range(0, 4).unwrap();
        assert_eq!(first, "中".as_bytes());
        assert_eq!(next, 3);
        let (second, next) = buffer.bytes_range(next, 4).unwrap();
        assert_eq!(second, "🙂".as_bytes());
        assert_eq!(next, 7);
        let (last, next) = buffer.bytes_range(next, usize::MAX).unwrap();
        assert_eq!(last, b"z");
        assert_eq!(next, 8);
        assert_eq!(buffer.bytes_range(next, 4).unwrap(), (vec![], next));
    }

    #[tokio::test]
    async fn pipe_reader_flushes_eof_and_keeps_streams_separate() {
        let output = Arc::new(AsyncMutex::new(OutputBuffer::new(64)));
        let notify = Arc::new(Notify::new());
        let (mut writer, reader) = tokio::io::duplex(1);
        let task = tokio::spawn(read_into_buffer(
            reader,
            output.clone(),
            notify.clone(),
            OutputEncoding::Utf8,
        ));
        writer.write_all(b"\xe4\xb8").await.unwrap();
        // stderr must not be spliced into the middle of stdout's character.
        read_into_buffer(
            b"error".as_slice(),
            output.clone(),
            notify,
            OutputEncoding::Utf8,
        )
        .await;
        writer.write_all(b"\xad\xf0\x9f").await.unwrap();
        drop(writer);
        task.await.unwrap();
        assert_eq!(output.lock().await.data, "error中�".as_bytes());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn pipe_reader_flushes_unterminated_oem_line_at_eof() {
        if crate::tools::text::windows_oem_code_page() != 936 {
            return; // Fixed-CP936 decoder tests run on every Windows locale.
        }
        let output = Arc::new(AsyncMutex::new(OutputBuffer::new(64)));
        read_into_buffer(
            b"\xe4\xb8".as_slice(),
            output.clone(),
            Arc::new(Notify::new()),
            OutputEncoding::Auto,
        )
        .await;
        let buffer = output.lock().await;
        let (text, _, next) = buffer.bytes_since(0).unwrap();
        assert_eq!(text, "涓".as_bytes());
        assert_eq!(next, 3, "cursor counts normalized UTF-8 bytes");
    }

    #[test]
    fn validate_session_id_accepts_spawn_ids() {
        assert!(validate_session_id("sess_550e8400-e29b-41d4-a716-446655440000").is_ok());
    }

    #[test]
    fn validate_session_id_rejects_bad() {
        assert!(validate_session_id("").is_err());
        assert!(validate_session_id("nope").is_err());
        assert!(validate_session_id(&format!("sess_{}", "x".repeat(200))).is_err());
    }

    // --- end-to-end delivery against a local HTTP server ---

    struct TestServer {
        url: String,
        hits: Arc<std::sync::Mutex<Vec<(serde_json::Value, Option<String>)>>>,
    }

    /// Spawn a one-route axum server that records callback bodies + the raw
    /// query string (Heart authenticates on `?token=`, not on a header).
    async fn start_test_server(status: axum::http::StatusCode) -> TestServer {
        use axum::extract::{RawQuery, State};
        use axum::routing::post;

        type Hits = Arc<std::sync::Mutex<Vec<(serde_json::Value, Option<String>)>>>;
        let hits: Hits = Arc::new(std::sync::Mutex::new(Vec::new()));

        let app = axum::Router::new()
            .route(
                "/api/callback",
                post(
                    |State((hits, status)): State<(Hits, axum::http::StatusCode)>,
                     RawQuery(query): RawQuery,
                     body: String| async move {
                        let v = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                        hits.lock().unwrap().push((v, query));
                        status
                    },
                ),
            )
            .with_state((Arc::clone(&hits), status));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        TestServer {
            url: format!("http://{addr}/api/callback"),
            hits,
        }
    }

    /// Poll until the server has `n` hits, or give up after `timeout`.
    async fn wait_for_hits(server: &TestServer, n: usize, timeout: Duration) -> usize {
        let deadline = time::Instant::now() + timeout;
        loop {
            let got = server.hits.lock().unwrap().len();
            if got >= n || time::Instant::now() >= deadline {
                return got;
            }
            time::sleep(Duration::from_millis(25)).await;
        }
    }

    #[tokio::test]
    async fn callback_posted_on_process_exit() {
        use crate::config::PortalConfig;

        let server = start_test_server(axum::http::StatusCode::OK).await;
        let cb = HeartCallback::new();
        let pm = ProcessManager::new(cb.clone());
        cb.set(
            server.url.clone(),
            "tok_secret".to_string(),
            "alice-laptop".to_string(),
        );

        let mut config = PortalConfig::default();
        config.security.workspace_root = std::env::current_dir().unwrap();
        let info = pm
            .spawn(&config, "echo portal_callback_test", ".", &[])
            .await
            .unwrap();

        assert_eq!(wait_for_hits(&server, 1, Duration::from_secs(10)).await, 1);
        let (body, query) = server.hits.lock().unwrap()[0].clone();

        assert_eq!(query.as_deref(), Some("token=tok_secret"));
        assert_eq!(body["source"], "portal");
        assert_eq!(body["task_id"], info.session_id);
        assert_eq!(body["result"]["exit_code"], 0);
        assert_eq!(body["result"]["portal_name"], "alice-laptop");
        assert_eq!(body["result"]["workdir"], ".");
        assert_eq!(body["result"]["truncated"], false);
        assert!(body["result"]["output"]
            .as_str()
            .unwrap()
            .contains("portal_callback_test"));
    }

    #[tokio::test]
    async fn no_callback_without_config() {
        use crate::config::PortalConfig;

        let server = start_test_server(axum::http::StatusCode::OK).await;
        // Deliberately unconfigured HeartCallback — standalone mode.
        let pm = ProcessManager::new(HeartCallback::new());

        let mut config = PortalConfig::default();
        config.security.workspace_root = std::env::current_dir().unwrap();
        pm.spawn(&config, "echo standalone", ".", &[])
            .await
            .unwrap();

        assert_eq!(wait_for_hits(&server, 1, Duration::from_secs(2)).await, 0);
    }

    #[tokio::test]
    async fn killed_session_suppresses_callback() {
        use crate::config::PortalConfig;

        let server = start_test_server(axum::http::StatusCode::OK).await;
        let cb = HeartCallback::new();
        let pm = ProcessManager::new(cb.clone());
        cb.set(server.url.clone(), "tok".to_string(), "p".to_string());

        let mut config = PortalConfig::default();
        config.security.workspace_root = std::env::current_dir().unwrap();
        let info = pm.spawn(&config, "sleep 30", ".", &[]).await.unwrap();
        pm.kill(&info.session_id).await.unwrap();

        assert_eq!(wait_for_hits(&server, 1, Duration::from_secs(2)).await, 0);
    }

    #[tokio::test]
    async fn kill_all_suppresses_callback() {
        use crate::config::PortalConfig;

        let server = start_test_server(axum::http::StatusCode::OK).await;
        let cb = HeartCallback::new();
        let pm = ProcessManager::new(cb.clone());
        cb.set(server.url.clone(), "tok".to_string(), "p".to_string());

        let mut config = PortalConfig::default();
        config.security.workspace_root = std::env::current_dir().unwrap();
        pm.spawn(&config, "sleep 30", ".", &[]).await.unwrap();
        pm.kill_all().await;

        assert_eq!(wait_for_hits(&server, 1, Duration::from_secs(2)).await, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kill_terminates_the_owned_process_group_not_only_the_shell() {
        use crate::config::PortalConfig;

        let root =
            std::env::temp_dir().join(format!("portal-process-tree-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut config = PortalConfig::default();
        config.security.workspace_root = root.clone();
        let pm = ProcessManager::new(HeartCallback::new());
        // Ignore TERM so the five-second escalation is required. The child
        // would outlive the shell if kill() signalled only the leader PID.
        let info = pm
            .spawn(
                &config,
                "trap '' TERM; (sleep 6; echo leaked > child.txt) & wait",
                ".",
                &[],
            )
            .await
            .unwrap();
        time::sleep(Duration::from_millis(100)).await;
        pm.kill(&info.session_id).await.unwrap();
        time::sleep(Duration::from_secs(2)).await;
        assert!(!root.join("child.txt").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn blocked_stdin_write_does_not_hold_the_session_lock() {
        use crate::config::PortalConfig;

        let root =
            std::env::temp_dir().join(format!("portal-process-stdin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut config = PortalConfig::default();
        config.security.workspace_root = root.clone();
        let pm = Arc::new(ProcessManager::new(HeartCallback::new()));
        let info = pm.spawn(&config, "sleep 30", ".", &[]).await.unwrap();
        let writer = {
            let pm = Arc::clone(&pm);
            let session_id = info.session_id.clone();
            tokio::spawn(async move { pm.write_stdin(&session_id, &vec![b'x'; 256 * 1024]).await })
        };
        time::sleep(Duration::from_millis(50)).await;
        tokio::time::timeout(Duration::from_secs(2), pm.kill(&info.session_id))
            .await
            .expect("kill must not wait for a blocked stdin write")
            .unwrap();
        let _ = writer.await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn unauthorized_response_is_not_retried() {
        use crate::config::PortalConfig;

        let server = start_test_server(axum::http::StatusCode::UNAUTHORIZED).await;
        let cb = HeartCallback::new();
        let pm = ProcessManager::new(cb.clone());
        cb.set(server.url.clone(), "bad".to_string(), "p".to_string());

        let mut config = PortalConfig::default();
        config.security.workspace_root = std::env::current_dir().unwrap();
        pm.spawn(&config, "echo nope", ".", &[]).await.unwrap();

        assert_eq!(wait_for_hits(&server, 1, Duration::from_secs(10)).await, 1);
        // First retry would land 2s later — confirm it never comes.
        time::sleep(Duration::from_secs(3)).await;
        assert_eq!(server.hits.lock().unwrap().len(), 1);
    }

    // ── S4d: a session a Portal shutdown stopped is told to the being by the next Portal ──
    //
    // The sessions are real processes this test's manager started. Heart is a local HTTP server that writes down
    // what it is sent. "The next Portal" is a second manager (or tool host) over the same file: no Portal process
    // is started or killed here; `scripts/s4d-shutdown-session-demo.mjs` in the client does that with the binary.

    /// What one shutdown test has: a directory of its own, and the file the stopped sessions are written to.
    struct Shutdown { root: std::path::PathBuf, file: std::path::PathBuf, config: PortalConfig }

    impl Shutdown {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!("portal-shutdown-{tag}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(root.join("workspace")).unwrap();
            let mut config = PortalConfig::default();
            config.security.workspace_root = root.join("workspace");
            config.security.permission_mode = crate::config::PermissionMode::FullAccess;
            config.kits_enabled = false;
            config.subagent.state_dir = Some(root.join("state").display().to_string());
            Self { file: root.join("state").join(shutdown_sessions::FILE_NAME), root, config }
        }

        /// A Portal's manager over the file, with `heart` to tell, or with nobody to tell.
        fn portal(&self, heart: Option<&TestServer>) -> Arc<ProcessManager> {
            let callback = HeartCallback::new();
            if let Some(heart) = heart {
                callback.set(heart.url.clone(), "tok".to_string(), "alice-laptop".to_string());
            }
            Arc::new(ProcessManager::recording_shutdowns(callback, self.file.clone()))
        }

        async fn start(&self, portal: &ProcessManager, command: &str) -> SessionInfo {
            portal.spawn_with_shell(&self.config, command, ".", &[], ExecShell::Default, OutputEncoding::Auto.for_shell(ExecShell::Default), None, Some("scene-42")).await.unwrap()
        }

        /// The sessions on file, as the next Portal reads them.
        fn on_file(&self) -> Vec<serde_json::Value> {
            match std::fs::read_to_string(&self.file) {
                Ok(text) => serde_json::from_str::<serde_json::Value>(&text).unwrap()["sessions"].as_array().unwrap().clone(),
                Err(_) => Vec::new(),
            }
        }

        /// A session that has written `begun` and sleeps, stopped by a shutdown of the Portal that started it.
        async fn stopped_by_a_shutdown(&self, heart: &TestServer) -> SessionInfo {
            let portal = self.portal(Some(heart));
            let session = self.start(&portal, "TOKEN=sk-secret sh -c 'echo begun; sleep 30'\necho a second line").await;
            wait_for_output(&portal, &session.session_id, "begun").await;
            portal.kill_all().await;
            session
        }
    }

    impl Drop for Shutdown {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    async fn wait_for_output(portal: &ProcessManager, session_id: &str, text: &str) {
        for _ in 0..200 {
            if String::from_utf8_lossy(&portal.log(session_id, 0, 4096).await.unwrap().output).contains(text) {
                return;
            }
            time::sleep(Duration::from_millis(25)).await;
        }
        panic!("{session_id} never wrote {text}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_shutdown_writes_down_the_running_sessions_the_being_was_to_be_woken_for() {
        let f = Shutdown::new("writes");
        let heart = start_test_server(axum::http::StatusCode::OK).await;
        let portal = f.portal(Some(&heart));
        // One that is running, one the being killed itself, one that has ended and woken the being already.
        let running = f.start(&portal, "TOKEN=sk-secret sh -c 'echo begun; sleep 30'\necho a second line").await;
        let killed = f.start(&portal, "sleep 31").await;
        let ended = f.start(&portal, "echo done").await;
        wait_for_output(&portal, &running.session_id, "begun").await;
        portal.kill(&killed.session_id).await.unwrap();
        assert_eq!(wait_for_hits(&heart, 1, Duration::from_secs(10)).await, 1);
        assert_eq!(heart.hits.lock().unwrap()[0].0["task_id"], ended.session_id);
        assert_eq!(f.on_file(), Vec::<serde_json::Value>::new(), "nothing is written before a shutdown");
        let before = crate::subagent::ledger::now_ms();

        portal.kill_all().await;

        let on_file = f.on_file();
        assert_eq!(on_file.len(), 1, "{on_file:?}");
        let entry = &on_file[0];
        assert_eq!(entry["session_id"], running.session_id);
        // The first line, without the variable in front of it. Nothing of the environment is on file.
        assert_eq!(entry["command"], "sh -c 'echo begun; sleep 30'");
        assert!(!std::fs::read_to_string(&f.file).unwrap().contains("sk-secret"));
        assert_eq!((&entry["scene_id"], &entry["workdir"]), (&serde_json::json!("scene-42"), &serde_json::json!(".")));
        assert_eq!(entry["reason"], "门户关机 (Portal shut down while the session was running)");
        let (started, stopped) = (entry["started_ms"].as_u64().unwrap(), entry["stopped_ms"].as_u64().unwrap());
        assert!(started <= stopped && stopped >= before && started > 1_600_000_000_000, "{entry}");
        assert_eq!((&entry["output"], &entry["total_output_bytes"]), (&serde_json::json!("begun\n"), &serde_json::json!(6)));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&f.file).unwrap().permissions().mode() & 0o777, 0o600);
        // The shutdown itself wakes nobody, as before.
        time::sleep(Duration::from_secs(1)).await;
        assert_eq!(heart.hits.lock().unwrap().len(), 1);
        assert!(matches!(portal.list().await.iter().find(|s| s.session_id == running.session_id).unwrap().status, ProcessStatus::Exited(_)));
    }

    #[tokio::test]
    async fn a_shutdown_writes_nothing_down_where_there_is_nobody_to_tell() {
        let f = Shutdown::new("nobody");
        // Standalone: no callback target. And a manager that was given no file, as a task's tool bridge has no target.
        let standalone = f.portal(None);
        f.start(&standalone, "sleep 30").await;
        standalone.kill_all().await;
        let heart = start_test_server(axum::http::StatusCode::OK).await;
        let callback = HeartCallback::new();
        callback.set(heart.url.clone(), "tok".to_string(), "p".to_string());
        let without_file = ProcessManager::new(callback);
        f.start(&without_file, "sleep 30").await;
        without_file.kill_all().await;
        assert!(!f.file.exists());
        assert!(!f.root.join("state").exists(), "nothing was created for it either");
    }

    #[tokio::test]
    async fn the_next_portal_tells_the_being_once_of_a_session_the_shutdown_stopped() {
        let f = Shutdown::new("tells");
        let heart = start_test_server(axum::http::StatusCode::OK).await;
        let session = f.stopped_by_a_shutdown(&heart).await;
        assert_eq!(f.on_file().len(), 1);
        assert_eq!(heart.hits.lock().unwrap().len(), 0);

        // The next Portal starts and has a callback target.
        f.portal(Some(&heart)).tell_stopped_by_shutdown().await;
        let hits = heart.hits.lock().unwrap().clone();
        assert_eq!(hits.len(), 1);
        let (body, query) = &hits[0];
        assert_eq!(query.as_deref(), Some("token=tok"));
        assert_eq!((&body["source"], &body["task_id"]), (&serde_json::json!("portal"), &serde_json::json!(session.session_id)));
        let result = &body["result"];
        assert_eq!((&result["status"], &result["error"]), (&serde_json::json!("interrupted"), &serde_json::json!("门户关机 (Portal shut down while the session was running)")));
        assert_eq!((&result["session_id"], &result["exit_code"], &result["portal_name"]), (&serde_json::json!(session.session_id), &serde_json::json!(137), &serde_json::json!("alice-laptop")));
        assert_eq!((&result["command"], &result["output"], &result["truncated"]), (&serde_json::json!("sh -c 'echo begun; sleep 30'"), &serde_json::json!("begun\n"), &serde_json::json!(false)));
        assert!(body["summary"].as_str().unwrap().contains("门户关机"), "{body}");
        // Heart accepted it: the session is off the file, and the file with it.
        assert!(!f.file.exists());

        // Portal starts again, and again: the being is not told a second time.
        f.portal(Some(&heart)).tell_stopped_by_shutdown().await;
        f.portal(Some(&heart)).tell_stopped_by_shutdown().await;
        assert_eq!(heart.hits.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_session_heart_did_not_accept_stays_on_file_for_the_next_start() {
        let f = Shutdown::new("kept");
        let accepting = start_test_server(axum::http::StatusCode::OK).await;
        let session = f.stopped_by_a_shutdown(&accepting).await;
        let entry = f.on_file();

        // Heart turns it down (a 4xx is not tried again within one start), then is not there at all.
        let refusing = start_test_server(axum::http::StatusCode::UNAUTHORIZED).await;
        f.portal(Some(&refusing)).tell_stopped_by_shutdown().await;
        assert_eq!(refusing.hits.lock().unwrap().len(), 1);
        assert_eq!(f.on_file(), entry, "kept as it was");
        f.portal(Some(&refusing)).tell_stopped_by_shutdown().await;
        assert_eq!(refusing.hits.lock().unwrap().len(), 2, "tried again by the next start");
        assert_eq!(f.on_file(), entry);
        // No callback target at all: nothing is tried and nothing is lost.
        f.portal(None).tell_stopped_by_shutdown().await;
        assert_eq!(f.on_file(), entry);

        // Heart is back: told once, and taken off.
        f.portal(Some(&accepting)).tell_stopped_by_shutdown().await;
        f.portal(Some(&accepting)).tell_stopped_by_shutdown().await;
        let hits = accepting.hits.lock().unwrap().clone();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0["task_id"], session.session_id);
        assert_eq!(f.on_file(), Vec::<serde_json::Value>::new());
    }

    #[tokio::test]
    async fn a_tool_host_that_shuts_down_and_starts_again_tells_the_being_of_the_session_heart_started() {
        // The whole path in one process: Heart's own portal_exec call with its scene, the shutdown every exit path
        // of Portal runs, and the start that is given a callback target.
        let f = Shutdown::new("host");
        let heart = start_test_server(axum::http::StatusCode::OK).await;
        let first = crate::tools::ToolHost::new(&f.config);
        first.set_callback_config(heart.url.clone(), "tok".to_string(), "alice-laptop".to_string());
        let started = first.call_with_scene("portal_exec", serde_json::json!({"command":"sleep 600", "background":true}), Some("scene-42")).await.unwrap();
        assert_ne!(started["isError"], true, "{started}");
        let session: serde_json::Value = serde_json::from_str(started["content"][0]["text"].as_str().unwrap()).unwrap();
        first.kill_all_managed_processes().await;
        let on_file = f.on_file();
        assert_eq!((on_file.len(), &on_file[0]["session_id"], &on_file[0]["scene_id"]), (1, &session["session_id"], &serde_json::json!("scene-42")));
        assert_eq!(heart.hits.lock().unwrap().len(), 0);

        let second = crate::tools::ToolHost::new(&f.config);
        second.set_callback_config(heart.url.clone(), "tok".to_string(), "alice-laptop".to_string());
        assert_eq!(wait_for_hits(&heart, 1, Duration::from_secs(10)).await, 1);
        let body = heart.hits.lock().unwrap()[0].0.clone();
        assert_eq!((&body["task_id"], &body["result"]["status"]), (&session["session_id"], &serde_json::json!("interrupted")));
        assert!(body["result"]["error"].as_str().unwrap().contains("门户关机"));
        for _ in 0..200 {
            if !f.file.exists() { break; }
            time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!f.file.exists());
        second.kill_all_managed_processes().await;

        let third = crate::tools::ToolHost::new(&f.config);
        third.set_callback_config(heart.url.clone(), "tok".to_string(), "alice-laptop".to_string());
        time::sleep(Duration::from_secs(1)).await;
        assert_eq!(heart.hits.lock().unwrap().len(), 1, "told once");
        third.kill_all_managed_processes().await;
    }
}
