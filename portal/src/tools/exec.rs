//! Exec tool — run shell commands.

use crate::config::PortalConfig;
use crate::exec_policy::{
    validate_exec_allowlist, validate_shell_command, ExecShell,
};
use crate::process_manager::ProcessManager;
use crate::subagent::task_tools::TaskTools;
use crate::tools::text::{OutputDecoder, OutputEncoding};
use anyhow::Result;
use serde_json::Value;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt};
use tracing::debug;

/// `task` is the sub-agent task the call is made for, when its executor made it through the tool bridge. The
/// process started for it is then on the task's record for as long as it runs. A call from Heart has none.
pub async fn execute(
    config: &PortalConfig,
    process_manager: &Arc<ProcessManager>,
    arguments: Value,
    task: Option<&TaskTools>,
    scene_id: Option<&str>,
) -> Result<Value> {
    let command = arguments
        .get("command")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("Missing 'command' argument"))?;
    let shell = ExecShell::parse(arguments.get("shell"))?;
    validate_shell_command(shell, command)?;
    let output_encoding = OutputEncoding::parse(arguments.get("output_encoding"))?.for_shell(shell);

    let workdir = arguments
        .get("workdir")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| config.security.workspace_root.to_string_lossy().to_string());

    let timeout_secs = arguments
        .get("timeout_secs")
        .and_then(super::value_as_u64)
        .unwrap_or_else(|| {
            debug!("Missing timeout_secs argument, using default 30 seconds");
            30
        })
        .min(300);

    let max_output_bytes = arguments
        .get("max_output_bytes")
        .and_then(super::value_as_u64)
        .unwrap_or(100_000)
        .clamp(1, 100_000) as usize;
    let started = std::time::Instant::now();
    let background = arguments
        .get("background")
        .and_then(super::value_as_bool)
        .unwrap_or_else(|| {
            debug!("Missing background argument, using synchronous execution");
            false
        });

    validate_exec_allowlist(command, &config.security.exec_allowlist)?;

    if background {
        let info = process_manager
            .spawn_with_shell(config, command, &workdir, &[], shell, output_encoding, task, scene_id)
            .await?;
        return Ok(serde_json::json!({
            "content": [{
                "type": "text",
                "text": serde_json::to_string(&serde_json::json!({
                    "session_id": info.session_id,
                    "pid": info.pid,
                    "status": "running",
                    "output_encoding": info.output_encoding.as_str()
                }))?
            }],
            "isError": false
        }));
    }

    debug!(
        "exec: {} (workdir: {}, timeout: {}s)",
        command, workdir, timeout_secs
    );

    let mut cmd = crate::sandbox::shell_command(config, command, &workdir, shell)?;

    // Drain both pipes concurrently, retaining bounded UTF-8 output while counting all bytes.
    // kill_on_drop also covers cancellation of the tool call or its timeout future.
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // The task's record says a process is being started before it is, so a Portal that dies in between leaves a
    // mark of it. The group is on the record from the start until it is killed, which every way out below does
    // before it reaps the leader. A call that is dropped is killed by `owner`, and the record goes with it.
    #[cfg(unix)]
    let mut recorded = match task {
        Some(task) => Some(task.starting().await),
        None => None,
    };
    #[cfg(not(unix))]
    let _ = task;
    let (mut child, owner) = crate::mcp::ProcessOwner::spawn_exec(&mut cmd)
        .map_err(|e| anyhow::anyhow!("Failed to execute: {}", e))?;
    #[cfg(unix)]
    if let Some(recorded) = recorded.as_mut() {
        recorded.started(owner.group()).await;
    }
    let stdout_pipe = child.stdout.take().expect("piped stdout");
    let stderr_pipe = child.stderr.take().expect("piped stderr");
    let wait = async {
        let status = tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), async {
            #[cfg(unix)]
            {
                owner.wait_unreaped().await?;
                owner.terminate();
                if let Some(recorded) = recorded.take() {
                    recorded.remove().await;
                }
            }
            let status = child.wait().await?;
            #[cfg(windows)]
            owner.terminate();
            Ok::<_, std::io::Error>(status)
        }).await;
        match status {
            Ok(status) => status.map(Some),
            Err(_) => {
                #[cfg(windows)]
                if config.security.permission_mode != crate::config::PermissionMode::FullAccess {
                    if let Some(pid) = child.id() { crate::windows_sandbox::cancel(pid).await; }
                }
                owner.terminate();
                #[cfg(unix)]
                if let Some(recorded) = recorded.take() {
                    recorded.remove().await;
                }
                child.kill().await?;
                Ok(None)
            }
        }
    };
    let (status, stdout_capture, stderr_capture) = tokio::try_join!(
        wait,
        capture(stdout_pipe, output_encoding, max_output_bytes),
        capture(stderr_pipe, output_encoding, max_output_bytes)
    )
    .map_err(|e| anyhow::anyhow!("Failed to execute: {}", e))?;
    let timed_out = status.is_none();
    let exit_code = status.map(|status| status.code().unwrap_or(-1));
    let stdout_bytes = stdout_capture.total;
    let stderr_bytes = stderr_capture.total;
    let stdout = stdout_capture.render();
    let stderr = stderr_capture.render();

    let mut text = format!(
        "{}{}",
        stdout,
        if !stderr.is_empty() {
            format!("\n--- stderr ---\n{}", stderr)
        } else {
            String::new()
        },
    );
    if timed_out {
        text.push_str(&format!("\nCommand timed out after {}s; the process tree was terminated.", timeout_secs));
    } else if let Some(exit_code) = exit_code.filter(|code| *code != 0) {
        text.push_str(&format!("\n(exit code: {})", exit_code));
    }

    // Truncate large outputs to avoid flooding the being's context
    let truncated = text.len() > max_output_bytes
        || stdout_capture.omitted() > 0
        || stderr_capture.omitted() > 0;
    if text.len() > max_output_bytes {
        let mut summary = OutputCapture::new(max_output_bytes);
        summary.push(&text);
        text = summary.render();
    }

    Ok(serde_json::json!({
        "content": [{ "type": "text", "text": text }],
        "isError": timed_out || exit_code != Some(0),
        "failure_code": if timed_out { Some("command_timeout") } else if matches!(exit_code, Some(127 | 9009)) { Some("command_not_found") } else if exit_code != Some(0) { Some("command_exit") } else { None },
        "next_action": if timed_out && arguments.get("sandbox_permissions").and_then(Value::as_str) == Some("require_escalated") {
            Some("查看已保留的输出，确认原因后调整 timeout_secs（最多 300 秒）；本次宿主授权只允许前台命令。不要原样反复重试。")
        } else if timed_out { Some("查看已保留的输出；长任务可使用 background=true，或在确认原因后调整 timeout_secs。不要原样反复重试。") }
            else if matches!(exit_code, Some(127 | 9009)) { Some("Python/Node 已由 Portal 内置；其他命令需确认项目依赖。内置解释器缺失时修复 Portal 安装，不要反复寻找宿主路径或生成启动器。") }
            else if exit_code != Some(0) { Some("查看 stderr 和退出码，修正命令、输入文件或依赖后再试。") } else { None },
        "truncated": truncated,
        "exit_code": exit_code,
        "duration_ms": started.elapsed().as_millis(),
        "total_output_bytes": stdout_bytes.saturating_add(stderr_bytes),
        "output_encoding": output_encoding.as_str()
    }))
}

// Independently implemented from the head/tail retention design in openai/codex
// unified_exec/head_tail_buffer.rs (e18a20d6). Preserve final errors as well as startup output.
struct OutputCapture {
    head: String,
    tail: String,
    total: usize,
    limit: usize,
    head_done: bool,
}
impl OutputCapture {
    fn new(limit: usize) -> Self {
        Self {
            head: String::new(),
            tail: String::new(),
            total: 0,
            limit,
            head_done: false,
        }
    }
    fn push(&mut self, text: &str) {
        self.total = self.total.saturating_add(text.len());
        let mut remaining = text;
        if !self.head_done {
            let prefix =
                super::text::byte_prefix(text, (self.limit / 2).saturating_sub(self.head.len()));
            self.head.push_str(prefix);
            remaining = &text[prefix.len()..];
            self.head_done = !remaining.is_empty() || self.head.len() == self.limit / 2;
        }
        self.tail.push_str(remaining);
        let tail_budget = self.limit.saturating_sub(self.head.len());
        if self.tail.len() > tail_budget {
            let mut drop = self.tail.len() - tail_budget;
            while !self.tail.is_char_boundary(drop) {
                drop += 1;
            }
            self.tail.drain(..drop);
        }
    }
    fn omitted(&self) -> usize {
        self.total.saturating_sub(self.head.len() + self.tail.len())
    }
    fn render(&self) -> String {
        if self.omitted() == 0 {
            return format!("{}{}", self.head, self.tail);
        }
        format!(
            "{}\n... (output truncated: {} UTF-8 bytes omitted) ...\n{}",
            self.head,
            self.omitted(),
            self.tail
        )
    }
}

async fn capture(
    mut pipe: impl AsyncRead + Unpin,
    encoding: OutputEncoding,
    limit: usize,
) -> std::io::Result<OutputCapture> {
    let mut decoder = OutputDecoder::new(encoding);
    let mut output = OutputCapture::new(limit);
    let mut buffer = [0u8; 8192];
    loop {
        let count = pipe.read(&mut buffer).await?;
        output.push(&decoder.push(&buffer[..count], count == 0));
        if count == 0 {
            break;
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn drains_large_output_preserving_both_ends_without_splitting_unicode() {
        let input = format!("start{}final error", "中🙂".repeat(200_000));
        let output = capture(input.as_bytes(), OutputEncoding::Utf8, 1024)
            .await
            .unwrap();
        assert!(output.head.len() + output.tail.len() <= 1024);
        assert!(output.render().starts_with("start"));
        assert!(output.render().ends_with("final error"));
        assert_eq!(output.total, input.len());
        assert!(!output.render().contains('�'));
    }
    #[test]
    fn small_output_is_exact_and_tiny_budgets_do_not_break_unicode() {
        for limit in 1..20 {
            let mut output = OutputCapture::new(limit);
            for part in ["a", "中", "🙂", "last"] {
                output.push(part);
            }
            assert!(output.head.len() + output.tail.len() <= limit);
            assert!(!output.render().contains('�'));
            if limit >= "a中🙂last".len() {
                assert_eq!(output.render(), "a中🙂last");
            }
        }
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_call_cleans_up_its_process_tree() {
        let workspace =
            std::env::temp_dir().join(format!("portal-exec-cancel-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut config = PortalConfig::default();
        config.security.workspace_root = workspace.clone();
        let manager = Arc::new(ProcessManager::new(
            crate::heart_callback::HeartCallback::new(),
        ));
        let task = tokio::spawn(async move {
            execute(&config, &manager, serde_json::json!({"command":"echo ready > ready.txt; (sleep 2; echo leaked > leaked.txt) & wait"}), None, None).await
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !workspace.join("ready.txt").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        task.abort();
        let _ = task.await;
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        assert!(!workspace.join("leaked.txt").exists());
        std::fs::remove_dir_all(workspace).unwrap();
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn bounded_result_keeps_final_stderr_and_structured_exit_status() {
        let manager = Arc::new(ProcessManager::new(
            crate::heart_callback::HeartCallback::new(),
        ));
        let mut config = PortalConfig::default();
        config.security.workspace_root = std::env::temp_dir();
        let result = execute(&config, &manager, serde_json::json!({"command":"printf 'START'; i=0; while [ $i -lt 1000 ]; do printf 'noise'; i=$((i+1)); done; printf 'FINAL ERROR' >&2; exit 7", "max_output_bytes":200}), None, None).await.unwrap();
        let output = result["content"][0]["text"].as_str().unwrap();
        assert!(output.starts_with("START"));
        assert!(output.contains("FINAL ERROR"));
        assert_eq!(result["exit_code"], 7);
        assert_eq!(result["truncated"], true);
        assert_eq!(result["total_output_bytes"], 5016);
        assert!(output.len() < 400);
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_terminates_descendants_before_they_can_modify_files() {
        let workspace =
            std::env::temp_dir().join(format!("portal-exec-timeout-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut config = PortalConfig::default();
        config.security.workspace_root = workspace.clone();
        let manager = Arc::new(ProcessManager::new(
            crate::heart_callback::HeartCallback::new(),
        ));
        let result = execute(&config, &manager, serde_json::json!({"command":"echo started; echo waiting >&2; (sleep 2; echo leaked > leaked.txt) & wait", "timeout_secs":1}), None, None).await;
        let result = result.unwrap();
        assert_eq!(result["isError"], true);
        assert_eq!(result["failure_code"], "command_timeout");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("started") && text.contains("waiting") && text.contains("timed out"));
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        assert!(!workspace.join("leaked.txt").exists());
        std::fs::remove_dir_all(workspace).unwrap();
    }
}
