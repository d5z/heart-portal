//! Exec tool — run shell commands.

use crate::config::PortalConfig;
use crate::exec_policy::{
    validate_exec_allowlist, validate_shell_command, ExecShell,
};
use crate::process_manager::ProcessManager;
use crate::tools::text::{OutputDecoder, OutputEncoding};
use anyhow::{Context, Result};
use serde_json::Value;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt};
use tracing::debug;

/// The reusable boundary comes from the same sandbox configuration as launch.
/// Shell text never chooses an isolation mode or a filesystem identity.
pub(super) fn sandbox_scope(config: &PortalConfig, args: &Value) -> Result<Value> {
    let workspace = &config.security.workspace_root;
    let root = workspace.canonicalize()?;
    let directory = match args.get("workdir").and_then(Value::as_str) {
        Some(path) => workspace.join(path).canonicalize()?,
        None => root.clone(),
    };
    sandbox_boundary(&root, &directory)
}

/// Only an authenticated Desktop request can propose a new sandbox root.
/// Use a canonical working directory, never a path embedded in shell text.
pub(super) async fn desktop_sandbox(
    config: &mut PortalConfig, args: &mut Value, projects: Option<&dyn super::client::ClientHandler>,
) -> Result<Value> {
    let base = super::file::canonical_workspace_root(config)?;
    let directory = base.join(args["workdir"].as_str().unwrap_or(".")).canonicalize()?;
    let root = if directory.starts_with(&base) { base } else { directory.clone() };
    validate_sandbox_root(config, &root, projects).await?;
    let boundary = sandbox_boundary(&root, &directory)?;
    args["workdir"] = serde_json::to_value(directory)?;
    config.security.workspace_root = root;
    Ok(boundary)
}

pub(super) async fn validate_sandbox_root(
    config: &PortalConfig, root: &std::path::Path, projects: Option<&dyn super::client::ClientHandler>,
) -> Result<()> {
    anyhow::ensure!(root.parent().is_some(), "Choose a project directory");
    anyhow::ensure!(!super::file::sensitive_read(config, root)?, "Protected sandbox directory");
    super::file::validate_desktop_location(config, root, projects).await
}

pub(crate) fn sandbox_boundary(root: &std::path::Path, directory: &std::path::Path) -> Result<Value> {
    anyhow::ensure!(directory.is_dir() && directory.starts_with(root), "Sandbox workdir must be inside the workspace");
    Ok(serde_json::json!({
        "root": root, "directory": directory,
        "rootObject": crate::permissions::identity(&root)?,
        "directoryObject": crate::permissions::identity(&directory)?,
    }))
}

pub(crate) fn task_sandbox(store: &crate::permissions::Store, id: &str, boundary: &Value) -> Value {
    serde_json::json!({"subject":store.subject(), "id":id, "boundary":boundary})
}

// Owned by one live execution, shared by all its concurrent Pi calls. Neither
// the decision nor a newly selected directory survives a retry or restart.
#[derive(Debug, Default)]
pub(crate) struct TaskAccess {
    decisions: Arc<tokio::sync::Mutex<std::collections::HashMap<String, (String, Value)>>>,
    pub operations: crate::permissions::operations::TaskDecisions,
    // Only the current delegation tree shares website decisions. Never store page URLs.
    pub sites: Arc<tokio::sync::Mutex<std::collections::HashMap<String, (i64, bool)>>>,
    pub files: Arc<tokio::sync::Mutex<crate::permissions::chat::FileChoices>>,
    pub directory: ProjectDirectory,
    // One device decision at a time, local to this submission or live task.
    pub device_stopped: tokio::sync::Mutex<bool>,
}

// A location for relative paths, never a permission. Bind only after approval.
type ProjectRoot = (std::path::PathBuf, String);

#[derive(Debug, Default)]
pub(crate) struct ProjectDirectory {
    selected: std::sync::Mutex<Option<ProjectRoot>>,
    // A delegated task keeps its own cwd. An absolute target within the
    // parent's project can use the same root for the ordinary grant lookup.
    inherited: Option<ProjectRoot>,
}

impl ProjectDirectory {
    // With no explicit working directory, only a single unambiguous local
    // folder in the task brief can be proposed. Never parse a shell command.
    pub(crate) fn task_folder(mut brief: &str) -> Option<std::path::PathBuf> {
        use std::path::{Component, Path};
        let mut folder = None;
        while !brief.is_empty() {
            brief = brief.trim_start_matches(|c: char| c.is_whitespace() || "：，。；、()（）".contains(c));
            let Some(first) = brief.chars().next() else { break };
            let token = if matches!(first, '"' | '\'' | '\x60') {
                let (quoted, rest) = brief[1..].split_once(first)?;
                brief = rest;
                quoted
            } else {
                let end = brief.find(|c: char| c.is_whitespace() || "：，。；、()（）".contains(c)).unwrap_or(brief.len());
                let (word, rest) = brief.split_at(end);
                brief = rest;
                word
            };
            let path = Path::new(token);
            if !path.is_absolute() { continue; }
            if path.parent().is_none() || path.components().any(|part| match part {
                Component::Normal(_) | Component::RootDir => false,
                #[cfg(windows)]
                Component::Prefix(prefix) => !matches!(prefix.kind(), std::path::Prefix::Disk(_)),
                _ => true,
            }) || folder.is_some_and(|previous| previous != path) {
                return None;
            }
            folder = Some(path);
        }
        let path = folder?;
        let real = path.canonicalize().ok()?;
        let plain = crate::config::workspace_path_from_canonical(real.clone());
        let same = if cfg!(windows) {
            path.to_str()?.replace('/', "\\").eq_ignore_ascii_case(plain.to_str()?)
        } else { path == plain };
        (same && real.is_dir()).then_some(real)
    }

    // The request may name a project while the first tool opens a descendant.
    // Match only real ancestors of that target. Text can suggest a directory
    // for review, never grant it or supply a path for filesystem access.
    pub(crate) fn proposal<'a>(target: &'a std::path::Path, request: &str) -> Option<&'a std::path::Path> {
        Self::mentioned(target, request).or_else(|| target.is_dir().then_some(target))
    }

    pub(crate) fn mentioned<'a>(target: &'a std::path::Path, request: &str) -> Option<&'a std::path::Path> {
        let normalize = |s: &str| if cfg!(windows) {
            s.replace('/', "\\").to_lowercase()
        } else { s.to_owned() };
        let message = normalize(request);
        let directory = target.is_dir();
        target.ancestors().skip(usize::from(!directory)).find(|dir| {
            if dir.parent().is_none() { return false; }
            let path = crate::config::workspace_path_from_canonical(dir.to_path_buf());
            let Some(text) = path.to_str() else { return false };
            let name = normalize(text);
            message.match_indices(&name).any(|(offset, _)| {
                let before = message[..offset].chars().next_back();
                let rest = message[offset + name.len()..].trim_start_matches(std::path::MAIN_SEPARATOR);
                before.is_none_or(|c| !c.is_ascii_alphanumeric() && !matches!(c, '/' | '\\' | '_' | '-' | '.'))
                    && rest.chars().next().is_none_or(|c| c.is_whitespace()
                        || "'\"\u{60}。，、；！？：」』】）),;!?]".contains(c))
            })
        })
    }

    fn root_for(&self, target: Option<&std::path::Path>) -> Option<ProjectRoot> {
        self.selected.lock().unwrap().clone().or_else(|| {
            self.inherited.as_ref().filter(|(root, _)| target.is_some_and(|path| path.starts_with(root))).cloned()
        })
    }

    pub fn current(&self, store: &crate::permissions::Store, target: Option<&std::path::Path>) -> Result<Option<std::path::PathBuf>> {
        let Some((path, object)) = self.root_for(target) else { return Ok(None) };
        anyhow::ensure!(path.canonicalize()? == path && crate::permissions::identity(&path)? == object,
            "Approved task directory changed");
        anyhow::ensure!(store.project_candidate(&path)?, "Task directory permission changed");
        Ok(Some(path))
    }

    pub fn select(&self, boundary: &Value, original: &std::path::Path) -> Result<()> {
        let root = std::path::PathBuf::from(boundary["root"].as_str().ok_or_else(|| anyhow::anyhow!("Missing sandbox root"))?);
        if root != original.canonicalize()? {
            let object = boundary["rootObject"].as_str().ok_or_else(|| anyhow::anyhow!("Missing sandbox identity"))?.to_owned();
            anyhow::ensure!(crate::permissions::identity(&root)? == object, "Task directory changed");
            let mut selected = self.selected.lock().unwrap();
            // A subsequently reviewed project may contain the first subfolder.
            // A narrower lookup must never move the task back to that folder.
            if selected.as_ref().is_none_or(|(old, _)| old.starts_with(&root)) {
                *selected = Some((root, object));
            }
        }
        Ok(())
    }
}

impl TaskAccess {
    // Carry resource permissions together with their resolution context.
    // The next submission still has its own source approval and step receipts.
    fn with_directory(&self, directory: ProjectDirectory) -> Arc<Self> {
        Arc::new(Self { decisions: self.decisions.clone(), operations: self.operations.clone(), sites: self.sites.clone(), files: self.files.clone(), directory, device_stopped: Default::default() })
    }

    pub fn delegated(&self) -> Arc<Self> {
        self.with_directory(ProjectDirectory {
            inherited: self.directory.root_for(None), ..Default::default()
        })
    }

    pub fn continuation(&self) -> Arc<Self> {
        self.with_directory(ProjectDirectory {
            selected: std::sync::Mutex::new(self.directory.root_for(None)), ..Default::default()
        })
    }

    pub async fn covers_file(&self, store: &crate::permissions::Store, scene: &str,
        path: &std::path::Path, impact: crate::permissions::Impact) -> Result<bool> {
        use crate::permissions::Decision;
        store.check_path(path)?;
        match store.evaluate(path, impact)? {
            Some(Decision::Deny) => return Ok(false),
            Some(Decision::Allow) => return Ok(true),
            _ => {}
        }
        let decisions = self.decisions.lock().await;
        let revision = store.current_revision()?;
        for (key, (answer, boundary)) in decisions.iter() {
            if answer == "deny" { continue; }
            let root = std::path::Path::new(boundary["root"].as_str().context("Missing root")?);
            let dir = std::path::Path::new(boundary["directory"].as_str().context("Missing directory")?);
            if !path.starts_with(dir) || !store.directory_review(root, path)? { continue; }
            let current = task_sandbox(store, "", &sandbox_boundary(root, dir)?);
            if &Self::key(&current, Some(scene), revision)? == key { return Ok(true); }
        }
        Ok(false)
    }

    fn key(task: &Value, scene: Option<&str>, revision: i64) -> serde_json::Result<String> {
        let boundary = &task["boundary"];
        serde_json::to_string(&(&task["subject"], &boundary["root"], &boundary["rootObject"],
            &boundary["directory"], &boundary["directoryObject"], scene, revision))
    }

    fn decision(decisions: &std::collections::HashMap<String, (String, Value)>, task: &Value,
        scene: Option<&str>, revision: i64) -> Result<Option<String>> {
        let key = |scope: &Value| Self::key(scope, scene, revision);
        if let Some((id, _)) = decisions.get(&key(task)?) { return Ok(Some(id.clone())); }
        let boundary = &task["boundary"];
        if boundary["directory"] == boundary["root"] { return Ok(None); }
        // sandbox_boundary has already checked canonical containment. Only
        // inherit down from an approved root, never up from a child.
        let mut parent = task.clone();
        parent["boundary"]["directory"] = boundary["root"].clone();
        parent["boundary"]["directoryObject"] = boundary["rootObject"].clone();
        Ok(decisions.get(&key(&parent)?).map(|(id, _)| id.clone()))
    }

    pub async fn review(&self, handler: &dyn super::client::ClientHandler,
        store: &crate::permissions::Store, task: &Value, original: &std::path::Path,
        request: &str, scene: Option<&str>, chat: bool) -> Result<String> {
        let mut decisions = self.decisions.lock().await;
        let revision = store.current_revision()?;
        let response = |id: String| if chat && id != "deny" { "allow-once".to_owned() } else { id };
        if let Some(answer) = Self::decision(&decisions, task, scene, revision)? {
            return Ok(response(answer));
        }
        let key = Self::key(task, scene, revision)?;
        let verb = if chat { "sandbox-review" } else { "security-approve" };
        let reply = handler.handle_client_command(verb, request, scene).await?;
        let temporary = reply == if chat { "allow-once" } else { "allow-task" };
        if !chat && (temporary || reply == "allow-folder" || uuid::Uuid::parse_str(&reply).is_ok()) {
            self.directory.select(&task["boundary"], original)?;
        }
        if temporary || reply == "deny" {
            let id = if reply == "deny" { reply } else { uuid::Uuid::new_v4().to_string() };
            decisions.insert(key, (id.clone(), task["boundary"].clone()));
            return Ok(response(id));
        }
        Ok(reply)
    }
}

pub(crate) async fn task_grant(
    handler: &dyn super::client::ClientHandler, task: &Value, scene: Option<&str>,
    store: &crate::permissions::Store, access: Option<&TaskAccess>, original: &std::path::Path,
) -> Result<Option<String>> {
    if let Some(access) = access {
        let decisions = access.decisions.lock().await;
        if let Some(id) = TaskAccess::decision(&decisions, task, scene, store.current_revision()?)? {
            return Ok((id != "deny").then_some(id));
        }
    }
    let request = serde_json::json!({"taskSandbox":task}).to_string();
    let result = handler.handle_client_command("sandbox-access", &request, scene).await?;
    if result == "missing" { return Ok(None); }
    uuid::Uuid::parse_str(&result)?;
    if let Some(access) = access { access.directory.select(&task["boundary"], original)?; }
    Ok(Some(result))
}

fn sandbox_failure(code: Option<i32>, stderr: &str) -> Option<&'static str> {
    if code != Some(126) { return None; }
    let detail = stderr.strip_prefix(crate::sandbox::WINDOWS_FAILURE)?;
    Some(if detail.trim_start().starts_with("Create AppContainer process:") { "sandbox_spawn" } else { "sandbox_setup" })
}

pub async fn execute(
    config: &PortalConfig,
    process_manager: &Arc<ProcessManager>,
    scene: Option<&str>,
    arguments: Value,
    explicit_workdir: bool,
    mut commands: tokio::sync::watch::Receiver<bool>,
    mut host: Option<crate::permissions::HostRun>,
) -> Result<Value> {
    let command = arguments
        .get("command")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("Missing 'command' argument"))?;
    let shell = ExecShell::parse(arguments.get("shell"))?;
    validate_shell_command(shell, command)?;
    let requested = OutputEncoding::parse(arguments.get("output_encoding"))?;
    // The Windows sandbox can emit OEM diagnostics before PowerShell sets
    // its UTF-8 console encoding. Use the same per-line decoder on both pipes.
    let output_encoding = if cfg!(windows) && config.security.permission_mode != crate::config::PermissionMode::FullAccess {
        requested
    } else {
        requested.for_shell(shell)
    };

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
            .spawn_with_shell(config, command, &workdir, &[], shell, output_encoding, scene, commands, host)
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

    debug!(timeout_secs, explicit_workdir, "Starting command");

    let mut cmd = crate::sandbox::shell_command(config, command, &workdir, shell)?;

    // Drain both pipes concurrently, retaining bounded UTF-8 output while counting all bytes.
    anyhow::ensure!(!commands.has_changed()? && *commands.borrow(), "Command permission changed before launch");
    if let Some(run) = &host { run.check()?; }
    let (mut child, owner) = crate::mcp::ProcessOwner::spawn_tool(&mut cmd, false, config, shell)
        .map_err(|e| anyhow::anyhow!("Failed to execute: {}", e))?;
    let stdout_pipe = child.stdout.take().expect("piped stdout");
    let stderr_pipe = child.stderr.take().expect("piped stderr");
    let wait = async {
        let wait_exit = async {
            #[cfg(unix)]
            {
                owner.wait_unreaped().await?;
                owner.terminate();
            }
            let status = child.wait().await?;
            #[cfg(windows)]
            owner.terminate();
            Ok::<_, std::io::Error>(status)
        };
        let revoked = tokio::select! {
            result = wait_exit => {
                if let Some(run) = host.take() { run.finish(result.is_ok() && owner.confirmed_stopped().await); }
                return result.map(Some);
            },
            _ = crate::permissions::HostRun::revoked(&mut host) => true,
            _ = commands.changed() => true,
            _ = tokio::time::sleep(std::time::Duration::from_secs(timeout_secs)) => false,
        };
        #[cfg(windows)]
        if config.security.permission_mode != crate::config::PermissionMode::FullAccess {
            if let Some(pid) = child.id() { crate::windows_sandbox::cancel(pid).await; }
        }
        owner.terminate();
        let _ = child.start_kill();
        let stopped = child.wait().await;
        let confirmed = stopped.is_ok() && owner.confirmed_stopped().await;
        if let Some(run) = host.take() { run.finish(confirmed); }
        if revoked {
            return Err(std::io::Error::other(if confirmed {
                "Command revoked. The local process exited. Earlier changes may remain. Check the destination before retrying."
            } else {
                "Command revoked. Process exit unconfirmed. Check the process and destination before retrying."
            }));
        }
        stopped?;
        Ok(None)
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
    let sandbox_error = sandbox_failure(exit_code, &stderr);
    if timed_out || exit_code != Some(0) {
        let os_code = stderr.split_once("(os error ").and_then(|(_, tail)| tail.split_once(')'))
            .and_then(|(code, _)| code.parse::<i32>().ok());
        tracing::warn!(?exit_code, timed_out, reason=super::failure_kind(&stderr), ?os_code,
            elapsed_ms=started.elapsed().as_millis() as u64, explicit_workdir,
            "Command failed");
    }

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
        "failure_code": if timed_out { Some("command_timeout") } else if sandbox_error.is_some() { sandbox_error } else if matches!(exit_code, Some(127 | 9009)) { Some("command_not_found") } else if exit_code != Some(0) { Some("command_exit") } else { None },
        "next_action": if timed_out { Some("查看已保留的输出；长任务可使用 background=true，或在确认原因后调整 timeout_secs。不要原样反复重试。") }
            else if sandbox_error == Some("sandbox_spawn") { Some("Windows 未能创建沙箱进程，命令尚未启动。核对工作目录和系统环境，不要改用宿主命令。") }
            else if sandbox_error.is_some() { Some("Windows 沙箱异常。先核对原始错误和实际产物，不要绕过沙箱或直接重复执行。") }
            else if matches!(exit_code, Some(127 | 9009)) { Some("Python/Node 已由 Portal 内置；其他命令需确认项目依赖。内置解释器缺失时修复 Portal 安装，不要反复寻找宿主路径或生成启动器。") }
            else if exit_code != Some(0) && matches!(super::failure_kind(&stderr), "EPERM" | "EACCES") {
                Some("检查实际工作目录和文件权限。外部项目请将已核实的项目目录绝对路径传给 workdir，命令中的目录参数不会切换沙箱。核对已产生的结果后再决定是否重试。")
            }
            else if exit_code != Some(0) && cfg!(windows) && config.security.permission_mode != crate::config::PermissionMode::FullAccess {
                Some(if explicit_workdir {
                    "查看 stderr、退出码和已有产物。命令在沙箱中执行，请核对 workdir 是否指向目标项目。命令中的路径不会切换沙箱。"
                } else {
                    "查看 stderr、退出码和已有产物。本次沙箱使用默认工作目录。对外部项目，每次都要用 workdir 指定已存在的项目目录绝对路径。创建文件或目录优先使用文件工具。"
                })
            }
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
    #[test]
    fn shell_exit_is_distinct_from_sandbox_creation_failure() {
        let error = format!("{} Create AppContainer process: (os error 2)", crate::sandbox::WINDOWS_FAILURE);
        assert_eq!(sandbox_failure(Some(126), &error), Some("sandbox_spawn"));
        assert_eq!(sandbox_failure(Some(126), crate::sandbox::WINDOWS_FAILURE), Some("sandbox_setup"));
        assert_eq!(sandbox_failure(Some(1), &error), None);
        assert_eq!(sandbox_failure(Some(126), "build failed"), None);
    }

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
    #[test]
    fn folder_review_uses_the_named_ancestor_before_the_first_read() -> Result<()> {
        // macOS can expose the temporary directory through the /var symlink.
        let temp = crate::config::workspace_path_from_canonical(std::env::temp_dir().canonicalize()?);
        let root = temp.join(format!("sample project {}", uuid::Uuid::new_v4()));
        let nested = root.join("nested");
        std::fs::create_dir_all(&nested)?;
        let file = nested.join("input.txt");
        std::fs::write(&file, "ok")?;
        let real = file.canonicalize()?;
        let project = root.canonicalize()?;
        let implicit = ProjectDirectory::task_folder;
        assert_eq!(implicit(&format!("Build \"{}\" now", root.display())), Some(project.clone()));
        assert_eq!(implicit(&format!("Build \"{}\" and \"{}\"", root.display(), nested.display())), None);
        assert_eq!(implicit(&format!("Check \"{}\"", file.display())), None);
        assert_eq!(implicit(&format!("Review \"{}\"", nested.join("..").display())), None);
        assert_eq!(implicit("Review a file"), None);
        let propose = |message: &str| ProjectDirectory::proposal(&real, message);
        assert_eq!(propose(&format!("构建 {} 项目", root.display())), Some(project.as_path()));
        assert_eq!(propose(&format!("Build \"{}\".", root.display())), Some(project.as_path()));
        assert_eq!(propose(&format!("Read {}", file.display())), None);
        assert_eq!(propose(&format!("Build {}-other", root.display())), None);
        assert_eq!(propose("Review a file"), None);
        #[cfg(windows)]
        assert_eq!(propose(&format!("Build {}", root.display().to_string().to_uppercase().replace('\\', "/"))), Some(project.as_path()));
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn confirmed_plan_reuses_only_the_matching_resource_decisions_once() -> Result<()> {
        let chats = crate::permissions::chat::Chats::default();
        let submit = |scene: &str, plan: Option<&str>, confirmed: Option<&str>| -> Result<_> {
            let id = chats.begin_submission(scene.into(), "request".into(),
                plan.map(str::to_owned), confirmed.map(str::to_owned))?;
            let (access, _) = chats.task_access(&id, scene).unwrap();
            chats.end(&id);
            Ok(access)
        };
        let planned = submit("first", Some("goal"), None)?;
        let root = std::env::temp_dir().canonicalize()?.join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&root)?;
        planned.directory.select(&sandbox_boundary(&root, &root)?, root.parent().unwrap())?;
        let other = submit("other", None, Some("goal"))?;
        assert!(other.directory.root_for(None).is_none());
        assert!(!Arc::ptr_eq(&planned.decisions, &other.decisions));
        let confirmed = submit("first", None, Some("goal"))?;
        assert!(Arc::ptr_eq(&planned.decisions, &confirmed.decisions));
        assert!(Arc::ptr_eq(&planned.files, &confirmed.files));
        let project = confirmed.directory.root_for(None).unwrap();
        assert_eq!(project.0, root);
        let child = confirmed.delegated();
        assert!(child.directory.root_for(None).is_none());
        assert!(child.directory.root_for(root.parent()).is_none());
        assert_eq!(child.directory.root_for(Some(&root.join("nested"))), Some(project));
        std::fs::remove_dir(&root)?;
        let next = submit("first", None, Some("goal"))?;
        assert!(!Arc::ptr_eq(&planned.decisions, &next.decisions));
        let pending = submit("first", Some("goal"), None)?;
        let different = submit("first", None, Some("another"))?;
        assert!(!Arc::ptr_eq(&pending.decisions, &different.decisions));
        Ok(())
    }

    #[test]
    fn scope_follows_the_actual_sandbox_directories_not_shell_text() -> Result<()> {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(root.join("nested"))?;
        let mut config = PortalConfig::default();
        config.security.workspace_root = root.clone();
        let scope = |args| sandbox_scope(&config, &args);
        let initial = scope(serde_json::json!({"command":"echo hello","workdir":"nested"}))?;
        assert_eq!(initial, scope(serde_json::json!({"command":"echo different","workdir":root.join("nested")}))?);
        let root_scope = scope(serde_json::json!({}))?;
        assert_ne!(initial, root_scope);
        let make = |boundary: &Value| serde_json::json!({"subject":"owner","id":"task","boundary":boundary});
        let key = |b: &Value| TaskAccess::key(&make(b), Some("scene"), 2).unwrap();
        let mut decisions = std::collections::HashMap::from([(key(&initial), ("child".to_owned(), initial.clone()))]);
        assert!(TaskAccess::decision(&decisions, &make(&root_scope), Some("scene"), 2)?.is_none());
        decisions.insert(key(&root_scope), ("root".to_owned(), root_scope.clone()));
        assert_eq!(TaskAccess::decision(&decisions, &make(&initial), Some("scene"), 2)?.as_deref(), Some("child"));
        decisions.remove(&key(&initial));
        let child = make(&initial);
        assert_eq!(TaskAccess::decision(&decisions, &child, Some("scene"), 2)?.as_deref(), Some("root"));
        assert!(TaskAccess::decision(&decisions, &child, Some("other"), 2)?.is_none());
        assert!(TaskAccess::decision(&decisions, &child, Some("scene"), 3)?.is_none());
        let mut delegated = child.clone();
        delegated["id"] = Value::from("delegated");
        assert_eq!(TaskAccess::decision(&decisions, &delegated, Some("scene"), 2)?.as_deref(), Some("root"));
        delegated["subject"] = Value::from("different");
        assert!(TaskAccess::decision(&decisions, &delegated, Some("scene"), 2)?.is_none());
        assert!(scope(serde_json::json!({"workdir":".."})).is_err());
        std::fs::rename(root.join("nested"), root.join("old"))?;
        std::fs::create_dir(root.join("nested"))?;
        assert_ne!(initial, scope(serde_json::json!({"workdir":"nested"}))?);
        std::fs::remove_dir_all(root)?;
        Ok(())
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
            let (_switch, commands) = tokio::sync::watch::channel(true);
            execute(&config, &manager, None, serde_json::json!({"command":"echo ready > ready.txt; (sleep 2; echo leaked > leaked.txt) & wait"}), false, commands, None).await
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
        let (_switch, commands) = tokio::sync::watch::channel(true);
        let result = execute(&config, &manager, None, serde_json::json!({"command":"printf 'START'; i=0; while [ $i -lt 1000 ]; do printf 'noise'; i=$((i+1)); done; printf 'FINAL ERROR' >&2; exit 7", "max_output_bytes":200}), false, commands, None).await.unwrap();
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
        let (_switch, commands) = tokio::sync::watch::channel(true);
        let result = execute(&config, &manager, None, serde_json::json!({"command":"echo started; echo waiting >&2; (sleep 2; echo leaked > leaked.txt) & wait", "timeout_secs":1}), false, commands, None).await;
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
