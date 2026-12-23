//! Tool host — manages built-in, custom (being-defined), and kit tools.
//! Built-in: exec, file, web. Custom: loaded from workspace/tools/mcp.toml.

pub(crate) const APPROVAL_LIMIT: usize = 16000;
// A directory or ordinary file decision covers a resource, not the document
// body. Only the review envelope is projected. Execution and conflict checks
// always use the original arguments, as do protected replacement previews.
pub(crate) fn approval_arguments<'a>(tool: &str, args: &'a Value, resource: bool) -> std::borrow::Cow<'a, Value> {
    if resource && matches!(tool, "portal_file_write" | "portal_file_edit") {
        if let Some(fields) = args.as_object() {
            let review = fields.iter()
                .filter(|(key, _)| !matches!(key.as_str(), "content" | "old_text" | "new_text" | "edits"))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            return std::borrow::Cow::Owned(Value::Object(review));
        }
    }
    std::borrow::Cow::Borrowed(args)
}

pub mod client;
pub mod custom;
mod device_args;
mod device_tools;
pub(crate) use device_tools::disabled_for as disabled_devices_for;
use device_args::RECORD;
pub(crate) mod system_copy;

const DESKTOP_ACTION: &str = "portal_desktop_action";

pub(crate) fn is_device_tool(name: &str) -> bool {
    device_tools::find(name).is_some() || matches!(name, RECORD | DESKTOP_ACTION | system_copy::TOOL)
}

fn desktop_actions() -> &'static [(&'static str, crate::permissions::Capability)] {
    use crate::permissions::Capability::*;
    if cfg!(windows) {
        &[
            ("captureWindow", ScreenCapture), ("captureDesktop", ScreenCapture), ("captureRegion", ScreenCapture),
            ("scrollUp", InputControl), ("scrollDown", InputControl),
            ("pageUp", InputControl), ("pageDown", InputControl),
            ("clickEditor", InputControl), ("typeText", InputControl),
        ]
    } else if cfg!(target_os = "macos") {
        &[("calendarDay", Calendar), ("remindersDay", Reminders), ("contactEmail", Contacts),
          ("selectedMail", Mail), ("selectedNote", Notes), ("pickPhoto", Photos)]
    } else {
        &[]
    }
}

pub(crate) mod exec;
mod local_access;
pub(crate) mod file;
mod oauth;
#[cfg(target_os = "macos")]
mod permissions;
mod process;
mod screenshot;
pub(crate) mod search;
pub(crate) mod security;
pub(crate) mod status;
pub(crate) mod subagent;
pub(crate) mod text;
#[cfg(test)]
mod utf8_tests;
mod web;

use crate::config::PortalConfig;
use crate::heart_callback::HeartCallback;
use crate::kits::{loader, manager::KitManager};
use crate::process_manager::ProcessManager;
use crate::subagent::SubagentManager;
use anyhow::{Context, Result};
use custom::CustomToolHost;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing::{info, warn};

// Child processes, adapters and model tools can put arbitrary content in
// errors. Emit only recognized categories, never the raw output or arguments.
pub(crate) fn failure_kind(message: &str) -> &'static str {
    if message.starts_with(device_args::INVALID) { "invalid_device_arguments" }
    else if message.contains("EPERM") { "EPERM" }
    else if message.contains("EACCES") { "EACCES" }
    else if message.contains("Create AppContainer process") { "sandbox_spawn" }
    else if message.contains("Windows sandbox failed") { "sandbox_setup" }
    else if message.contains("Shared sandbox authorization changed") { "grant_changed" }
    else if message.contains("directory changed") || message.contains("destination has changed") { "target_changed" }
    else if message.contains("denied") || message.contains("prohibited") { "denied" }
    else if message.contains("timed out") { "timeout" }
    else if message.contains("expired") { "expired" }
    else if message.contains("cancel") { "cancelled" }
    else { "operation_failed" }
}

pub(crate) const PROJECT_SCOPE_HINT: &str = "For a project task, set path or workdir to the specified project directory or a subdirectory. Keep discovery, builds and checks there. Expand scope only for an explicit request or a specific required dependency. Do not scan parent or sibling folders for examples or old reports.";

/// Tool metadata for tools/list response
#[derive(Debug, Clone, PartialEq)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Hosts all available tools (built-in + custom + kit), dispatches calls
#[derive(Clone)]
pub struct ToolHost {
    pub(crate) authenticated_relay: bool,
    chat: Option<crate::permissions::chat::Binding>,
    config: PortalConfig,
    pub(crate) delivery: Option<crate::subagent::ledger::Delivery>,
    client_handler: Arc<dyn client::ClientHandler>,
    custom: CustomToolHost,
    kits: KitManager,
    legacy_tools: Option<(bool,bool)>,
    pub process_manager: Arc<ProcessManager>,
    /// The being's native sub-agent. Always present; unavailable when pi is
    /// not installed, in which case its tools are not advertised.
    pub subagent: Arc<SubagentManager>,
    /// Shared Heart callback handle — every manager that can finish work
    /// asynchronously delivers through this one client/retry policy.
    callback: HeartCallback,
    /// Each connected client receives its own change cursor, including idle clients.
    tools_changed: tokio::sync::watch::Sender<u64>,
    kit_refresh_lock: Arc<tokio::sync::Mutex<()>>,
    custom_reload_lock: Arc<tokio::sync::Mutex<()>>,
    custom_changes: tokio::sync::watch::Sender<()>,
    commands: tokio::sync::watch::Sender<bool>,
    /// A controlled restart requested through the built-in portal_restart tool.
    restart_requested: Arc<AtomicBool>,
    restart_notify: Arc<tokio::sync::Notify>,
    restart_supported: bool,
    runtime: Arc<status::RuntimeStatus>,
}

impl ToolHost {
    #[cfg(test)]
    pub fn new(config: &PortalConfig) -> Self {
        Self::new_with_runtime(config, status::RuntimeStatus::for_test(config))
    }

    pub fn new_with_runtime(config: &PortalConfig, runtime: status::RuntimeStatus) -> Self {
        let loaded_kits = match loader::load_kits(config) {
            Ok(kits) => {
                if !kits.is_empty() {
                    info!("Loaded {} kit manifest(s)", kits.len());
                }
                kits
            }
            Err(err) => {
                warn!("Failed to load kits: {}", err);
                Vec::new()
            }
        };

        let callback = HeartCallback::new();

        Self {
            runtime: Arc::new(runtime),
            authenticated_relay:false, chat:None,
            delivery: None,
            config: config.clone(),
            client_handler: Arc::new(client::NoClientHandler),
            custom: CustomToolHost::new(),
            kits: KitManager::new(loaded_kits),
            legacy_tools: None,
            process_manager: Arc::new(ProcessManager::new(callback.clone())),
            subagent: SubagentManager::new(config, callback.clone()),
            callback,
            tools_changed: tokio::sync::watch::channel(0).0,
            kit_refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            custom_reload_lock: Arc::new(tokio::sync::Mutex::new(())),
            custom_changes: tokio::sync::watch::channel(()).0,
            commands: tokio::sync::watch::channel(config.tools.exec).0,
            restart_requested: Arc::new(AtomicBool::new(false)),
            restart_notify: Arc::new(tokio::sync::Notify::new()),
            restart_supported: std::env::var("HEART_PORTAL_SUPERVISED")
                .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
                .unwrap_or(false)
                || {
                    #[cfg(target_os = "macos")]
                    {
                        crate::macos_supervisor::attached()
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        false
                    }
                },
        }
    }

    pub fn with_client_handler(mut self, handler: Arc<dyn client::ClientHandler>) -> Self {
        if let Some(store) = handler.permissions() {
            self.commands = store.commands.get_or_init(|| self.commands.clone()).clone();
        }
        self.subagent.set_approval_handler(handler.clone());
        self.client_handler = handler;
        self
    }

    pub(crate) fn set_commands(&self, enabled: bool) {
        if self.commands.send_if_modified(|current| {
            let changed = *current != enabled;
            *current = enabled;
            changed
        }) {
            self.notify_tools_changed();
        }
    }

    /// Enable async callbacks for every manager at once (`--connect` mode).
    /// Replaces the old direct `process_manager.set_callback_config` call.
    ///
    pub fn set_callback_config(&self, url: String, token: String, portal_name: String) {
        let desktop = self.client_handler.is_desktop().then(|| self.client_handler.clone());
        self.callback.configure(url, token, portal_name, desktop);
    }

    pub(crate) async fn deliver_work_result(&self, id: String, mut result: Value, summary: String) -> Result<crate::heart_callback::Receipt> {
        let config = self.callback.config().context("Heart callback is not configured")?;
        result["portal_name"] = Value::String(config.portal_name.clone());
        let payload = serde_json::json!({
            "source": "portal",
            "task_id": id,
            "scene_id": result["scene_id"],
            "summary": summary,
            "result": result,
        });
        Ok(config.submit(id, payload, false).await)
    }

    // Local supervisor only. The supervisor clears its restart intent first.
    pub(crate) fn request_shutdown(&self) {
        self.restart_notify.notify_one();
    }

    /// Wait until a tool caller has requested a controlled Portal restart.
    pub async fn wait_for_restart(&self) {
        self.restart_notify.notified().await;
    }

    pub async fn kill_all_managed_processes(&self) {
        // Shut the sub-agent down alongside the rest: its daemon is a child
        // process too, and a leaked pi daemon outlives Portal otherwise.
        let cleanup = async {
            tokio::join!(
                self.process_manager.kill_all(),
                self.kits.shutdown(),
                self.custom.shutdown(),
                self.subagent.shutdown(),
            );
        };
        if tokio::time::timeout(std::time::Duration::from_secs(10), cleanup)
            .await
            .is_err()
        {
            warn!("Portal shutdown cleanup timed out; exiting so the supervisor can restart it");
        }
    }

    pub async fn cleanup_background_sessions(&self) {
        self.process_manager.cleanup().await;
        self.subagent.cleanup().await;
    }

    /// Load custom tools from workspace/tools/mcp.toml
    pub async fn load_custom_tools(&self) -> Result<usize> {
        let _guard = self.custom_reload_lock.lock().await;
        // Workspace code must not execute merely because a restricted Portal starts.
        // portal_tools_reload supplies the explicit host-operation approval instead.
        if self.legacy_tools.is_some() || !self.config.tools.custom_tools_enabled || self.config.security.permission_mode != crate::config::PermissionMode::FullAccess {
            return Ok(0);
        }
        let count = self.start_custom(None).await?;
        if count > 0 {
            self.notify_tools_changed();
        }
        Ok(count)
    }

    /// Pre-spawn eager kits (manifest.eager == true) so the first call has
    /// no cold-start latency. Failures are logged, not fatal.
    pub async fn warmup_kits(&self) {
        self.subagent.initialize().await;
        self.notify_tools_changed();
        if self.legacy_tools.is_none() && self.config.security.permission_mode == crate::config::PermissionMode::FullAccess {
            self.kits.warmup().await;
        }
        self.subagent.warmup().await;
    }

    /// Periodically re-scan the kits directory and refresh manifests in place.
    pub fn start_kit_refresh_task(&self) -> tokio::task::JoinHandle<()> {
        let host = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(
                status::KIT_REFRESH_INTERVAL_SECS,
            ));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut last_error = None;
            loop {
                interval.tick().await;
                match host.refresh_kits(false).await {
                    Err(err) => {
                        let message = err.to_string();
                        if last_error.as_ref() != Some(&message) {
                            warn!("Failed to refresh kits: {}", message);
                        }
                        last_error = Some(message);
                    }
                    Ok(_) => {
                        if last_error.take().is_some() {
                            info!("Kit refresh recovered");
                        }
                    }
                }
            }
        })
    }

    pub fn subscribe_tools_changed(&self) -> tokio::sync::watch::Receiver<u64> {
        self.tools_changed.subscribe()
    }

    pub(crate) fn notify_tools_changed(&self) {
        self.tools_changed
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }

    async fn refresh_kits(&self, force: bool) -> Result<crate::kits::manager::KitReloadReport> {
        self.refresh_kits_target(force, None).await
    }

    async fn refresh_kits_target(
        &self,
        force: bool,
        target: Option<&str>,
    ) -> Result<crate::kits::manager::KitReloadReport> {
        if !self.config.kits_enabled {
            return Ok(Default::default());
        }
        // Serialize scan + reconcile so an older background scan cannot undo
        // credentials/manifests just applied by an explicit reload.
        let _guard = self.kit_refresh_lock.lock().await;
        let mut fresh = self.scan_local_kits().await?;
        if self.legacy_tools.is_some() {
            let choices = self.kit_choices(&mut fresh, None)?;
            Self::apply_kit_tools(&mut fresh, &choices);
        }
        if let Some(target) = target {
            if !fresh.kits.iter().any(|kit| kit.manifest.name == target) {
                anyhow::bail!(
                    "Kit '{}' has no loadable manifest; check its installation and manifest.json",
                    target
                );
            }
        }
        let report = self.kits.refresh_kits_target(fresh, force, target).await;
        if report.changed() {
            self.notify_tools_changed();
        }
        Ok(report)
    }

    /// Reload custom tools and notify connected clients.
    async fn reload_custom_tools(&self, expected:Option<&[String]>) -> Result<(usize, Vec<String>)> {
        let _guard = self.custom_reload_lock.lock().await;

        if !self.config.tools.custom_tools_enabled {
            return Ok((0, vec![]));
        }
        // Reload from config
        let count = self.start_custom(expected).await?;
        let names: Vec<String> = self
            .custom
            .list_tools()
            .await
            .iter()
            .map(|t| t.name.clone())
            .collect();
        self.notify_tools_changed();
        info!("Tools reloaded: {} custom tools.", count);
        Ok((count, names))
    }

    /// List all available tools (built-in + custom)
    pub async fn list_tools(&self) -> Vec<ToolInfo> {
        let mut tools = self.list_builtin_tools();
        let custom = self.custom.list_tools().await;
        let kit_tools = self.kits.list_healthy_tools().await;
        let external: Vec<_> = custom.into_iter().chain(kit_tools).collect();
        let mut counts = std::collections::HashMap::new();
        for tool in &external {
            *counts.entry(tool.name.replace('-', "_")).or_insert(0) += 1;
        }
        tools.extend(external.into_iter().filter(|tool| {
            let name = tool.name.replace('-', "_");
            !name.starts_with("portal_") && counts[&name] == 1
        }));
        tools
    }

    /// List built-in tools only
    fn list_builtin_tools(&self) -> Vec<ToolInfo> {
        let mut tools = vec![ToolInfo {
            name: "portal_status".into(),
            description: "Read this running Portal's version, startup binary SHA-256 build ID, effective configuration paths and switches, live connection state and loaded kit summary. Read-only: no reload, process launch or credential values. Configuration presence does not validate service permissions. Use portal_kits_setup for kit authorization requirements.".into(),
            input_schema: serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false}),
        }];

        if self.client_handler.is_desktop() {
            let mut work_schema = serde_json::json!({"type":"object", "properties":{
                "operation":{"type":"string","description":"Omit for the Work catalog. Use a group (goal, project, task, run, delivery) to list its actions, group.action.help for one action's purpose and arguments, or group.action to execute it."},
                "id":{"type":"string","description":"Resource ID for an ID-only lookup. For extra fields such as cursor, put the resource ID and all fields in input or input_json instead."},
                "input_json":{"type":"string","description":"Operation arguments encoded as one JSON object. Use with act or other flat-parameter callers."},
                "input":{"type":"object","description":"Operation arguments as an object. Use only one of id, input, or input_json."}
            },"additionalProperties":false});
            tools.push(ToolInfo {
                name: "portal_work".into(),
                description: "Manage goals, projects, tasks, runs, and deliveries on the connected Desktop. Call with {} for the catalog, operation=task for task help, or operation=task.get.help for exact fields. Start with task.get for a known task ID or task.attention for the current scene. Use project.list to find a directory, task.create to save a to-do, run.executors to check availability, run.models with input {\"executor\":\"internal\"} to list saved Subagent models, and run.start to dispatch when asked. Read run.list, run.history, delivery.for-task, and delivery.get only as needed. Continue a page with next_cursor as cursor in the same operation. Desktop applies current permissions and scene rules.".into(),
                input_schema: work_schema.clone(),
            });
            work_schema["properties"]["capability"] = serde_json::json!({"type":"string","description":"Registered Desktop capability: work or scene. For Work calls, prefer portal_work."});
            work_schema["properties"]["operation"]["description"] = serde_json::json!("Pass /help alone for Desktop services and current built-in tools. With a capability, omit operation for its catalog or append .help to an operation for exact fields.");
            tools.push(ToolInfo {
                name: "portal_client".into(),
                description: "Discover Desktop services with operation=/help, or list registered capability names with {}. Use capability=scene to manage conversations. The main conversation is permanent. Prefer portal_work for Work operations.".into(),
                input_schema: work_schema,
            });
        }
        let exec_enabled = *self.commands.borrow();
        if exec_enabled {
            tools.push(ToolInfo {
                name: "portal_exec".to_string(),
                description: "Execute a shell command. Client releases bundle Python and Node on PATH; sandbox HOME, temp and caches are prepared automatically. Use python3/python or node directly without an environment setup tool. Desktop commands: @context [scene_id] reads recent messages (default: calling scene), @scenes lists conversations, @plugins lists enabled plugins. Use portal_work for Work operations. With background=true it returns a session_id immediately and, when the task finishes, Portal notifies you automatically — you will be woken with the exit code and output, so you can let go of it instead of polling. Prefer background=true for anything slow (builds, tests, long downloads). On Windows, select shell='powershell' and pass the script directly for PowerShell; do not invoke powershell.exe from the default cmd shell.".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "max_output_bytes": {"type":"integer","minimum":1,"maximum":100000,"description":"Foreground output budget in UTF-8 bytes (default 100000); use 16000 for routine checks. Pipes are drained with bounded memory. Exit status and duration are always returned separately."},
                        "command": {
                            "type": "string",
                            "description": "Shell command to execute. On Windows, PowerShell scripts require shell='powershell' and must be passed directly."
                        },
                        "shell": {
                            "type": "string",
                            "enum": ["default", "powershell"],
                            "description": "default: cmd.exe on Windows, sh elsewhere. powershell: Windows PowerShell with UTF-8 output and text file defaults; pass PowerShell script directly. Works in foreground and background."
                        },
                        "workdir": {
                            "type": "string",
                            "description": "Working directory. For a project outside the default workspace pass its absolute directory here. A directory option or cd inside command text does not select the sandbox."
                        },
                        "timeout_secs": {
                            "type": "integer",
                            "description": "Timeout in seconds (default: 30, sync mode only)"
                        },
                        "background": {
                            "type": "boolean",
                            "description": "If true, spawn in background and return session_id + pid (default: false)"
                        },
                        "output_encoding": {
                            "type": "string",
                            "enum": text::OutputEncoding::supported_values(),
                            "description": "Source output decoding for the child pipe created by portal_exec (default: auto). Non-Windows and unrestricted PowerShell default to UTF-8. Windows sandbox and cmd auto try UTF-8 then system OEM per line; non-ASCII lines may wait for newline/EOF (buffer capped at 64KiB). Use utf8 or oem for known encodings and immediate streaming; oem requires Windows. A mixed-encoding line is ambiguous. Responses are always UTF-8 text, including poll/log and callbacks. Kits that create their own child processes must decode those pipes themselves and emit valid UTF-8 MCP JSON."
                        }
                    },
                    "required": ["command"]
                }),
            });
        }
        if exec_enabled || self.client_handler.is_desktop() {
            let mut actions = process::SESSION_ACTIONS.to_vec();
            if exec_enabled { actions.push("write"); }
            tools.push(ToolInfo {
                name: "portal_process".to_string(),
                description: "Manage background shell sessions using the available actions. Responses include idle_s (seconds since last stdout/stderr) and total_output_bytes so you can tell silence from steady output. Background tasks notify you on their own when they finish, so polling is optional. 'kill' ends a session deliberately and suppresses that completion notification.".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": actions
                        },
                        "session_id": { "type": "string", "description": "Session id (required for poll, log, write, kill)" },
                        "timeout_ms": { "type": "integer", "description": "poll: wait up to this many ms for new output (default 5000, max 300000)" },
                        "offset": { "type": "integer", "minimum": 0, "description": "UTF-8 byte offset into normalized output (poll/log, default 0); use the returned next_offset. total_output_bytes uses the same units, not source-encoding bytes." },
                        "limit": { "type": "integer", "minimum": 1, "description": "Max UTF-8 bytes for log (default 65536). Must fit the next complete character; at least 4 avoids character-size errors." },
                        "data": { "type": "string", "description": "Data to write to stdin (write action, max 256KiB)" }
                    },
                    "required": ["action"]
                }),
            });
        }

        if let Some(store) = self.client_handler.permissions() {
            if let Ok(settings) = store.devices() {
                tools.extend(device_tools::catalog(&settings.enabled));
            }
        }
        if self.config.tools.web_fetch {
            tools.push(ToolInfo {
                name: "portal_web_fetch".to_string(),
                description: "Fetch content from a URL".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "url": {
                            "type": "string",
                            "description": "URL to fetch"
                        },
                        "max_chars": {
                            "type": "integer",
                            "description": "Maximum response body bytes (default: 50000); preserves complete UTF-8 characters"
                        }
                    },
                    "required": ["url"]
                }),
            });
        }

        if self.config.tools.file {
            tools.push(ToolInfo {
                name: "portal_file_copy".into(),
                description: "Stage a local input file into the workspace without shell commands or sending binary contents through the model. Copies one regular file up to 128 MiB, never overwrites an existing destination, and returns its path and sha256. Sensitive reads require approval. Default destination is inputs/<filename>.".into(),
                input_schema: serde_json::json!({"type":"object","properties":{
                    "path":{"type":"string","description":"Source file path"},
                    "destination":{"type":"string","description":"Workspace-relative destination, default inputs/<filename>; must not exist"}
                },"required":["path"]}),
            });
            tools.push(ToolInfo {
                name: "portal_file_read".to_string(),
                description: "Read file contents and return sha256 for conflict-aware edits. Returns text for text files, base64 for images. Text output is bounded even with offset/limit; use max_bytes for a smaller context budget. For large files, use offset (0-based line number) and limit to read specific sections instead of portal_exec head/tail.".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "include_metadata": {"type":"boolean","description":"For text files, return JSON with text, whole-file sha256, total_lines and truncated for conflict-aware edits. Default false returns plain text."},
                        "max_bytes": {"type":"integer","minimum":1,"maximum":100000,"description":"Text output budget (default 100000); applies to full and partial reads."},
                        "path": {
                            "type": "string",
                            "description": "Absolute or workspace-relative file path; outside/protected writes require approval in restricted modes"
                        },
                        "offset": {
                            "type": "integer",
                            "description": "Start reading from this line number (0-based, default: 0). Use with limit for large files."
                        },
                        "limit": {
                            "type": "integer",
                            "description": "Maximum number of lines to return. Omit to read all remaining lines from offset."
                        }
                    },
                    "required": ["path"]
                }),
            });

            tools.push(ToolInfo {
                name: "portal_file_write".to_string(),
                description: "Write content to a file (creates parent dirs automatically). Overwrites use atomic replacement and return a local preview link; Include the returned preview_link in your reply so desktop clients can open the file. For local HTML previews, use self-contained CSS/JavaScript or relative static assets; external network requests are unavailable. HTML and document work stays in the current conversation. Prefer portal_file_edit for follow-up changes. THE preferred way to write files — no shell escaping issues.\n\nModes:\n- Default: overwrite file with content\n- append=true: add to end of existing file\n- encoding=\"utf-8-sig\": use for CSV files opened directly in Windows Excel. Adds a UTF-8 BOM at the start of a new or overwritten file or when appending to an empty file.\n- encoding=\"base64\": decode base64 content before writing (for binary files)\n- unescape=true: process escape sequences (\\n to newline, \\t to tab). Default: content written as-is".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "create_only": {"type":"boolean","description":"Require a new file. Never overwrite or append to an existing name. Use for new deliverables. Cannot combine with expected_sha256."},
                        "expected_sha256": {"type":"string","description":"Optional sha256 from the latest file read or save; reject overwriting a changed file."},
                        "path": {
                            "type": "string",
                            "description": "Absolute or workspace-relative file path; outside/protected writes require approval in restricted modes"
                        },
                        "content": {
                            "type": "string",
                            "description": "File content. Use real newlines — they pass through correctly. No need for \\n or base64 workarounds for text files."
                        },
                        "append": {
                            "type": "boolean",
                            "description": "If true, append to file instead of overwriting (default: false)"
                        },
                        "encoding": {
                            "type": "string",
                            "enum": file::WRITE_ENCODINGS,
                            "description": "Default utf8 (alias utf-8) writes text as received. Use utf-8-sig for CSV opened directly in Windows Excel. Appending to a nonempty file preserves its existing header. Use base64 to decode binary content."
                        },
                        "unescape": {
                            "type": "boolean",
                            "description": "If true, process escape sequences (\n→newline, \t→tab). Default: false (content written as-is)."
                        }
                    },
                    "required": ["path", "content"]
                }),
            });

            tools.push(ToolInfo {
                name: "portal_file_edit".to_string(),
                description: "Apply focused exact-text edits instead of rewriting a whole file. Batch up to 64 edits to one file in a single call; all matches are validated before one atomic save. Optionally pass expected_sha256 from the latest file read or save to reject stale edits. Returns the saved local path, sha256 and preview link; include preview_link in your reply and continue in the same scene.\n\nBehavior:\n- Single match: replaces it, shows surrounding context\n- Multiple matches with count=1 (default): errors asking for more specific text\n- count=-1: replace ALL occurrences".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "expected_sha256": {"type":"string","description":"Optional sha256 from the latest file read or save; reject stale edits."},
                        "edits": {"type":"array","minItems":1,"maxItems":64,"description":"Ordered replacements applied to the same file in memory, then saved once. Use instead of top-level old_text/new_text.","items":{"type":"object","properties":{"old_text":{"type":"string"},"new_text":{"type":"string"},"count":{"type":"integer"},"unescape":{"type":"boolean"}},"required":["old_text","new_text"]}},
                        "path": {
                            "type": "string",
                            "description": "Absolute or workspace-relative file path; outside/protected writes require approval in restricted modes"
                        },
                        "old_text": {
                            "type": "string",
                            "description": "Exact text to find (multi-line supported with real newlines)"
                        },
                        "new_text": {
                            "type": "string",
                            "description": "Replacement text"
                        },
                        "count": {
                            "type": "integer",
                            "description": "How many occurrences to replace (default: 1). Use -1 for all. If 1 and multiple matches found, will error asking for more context."
                        },
                        "unescape": {
                            "type": "boolean",
                            "description": "If true, process escape sequences in old_text/new_text (\n→newline, \t→tab). Default: false (match/replace as-is)."
                        }
                    },
                    "required": ["path"],
                    "anyOf": [{"required":["old_text","new_text"]},{"required":["edits"]}]
                }),
            });

            tools.push(ToolInfo {
                name: "portal_file_list".to_string(),
                description: "List files and directories. Returns JSON array with name, size, is_dir, modified (unix timestamp) for each entry.".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Absolute or workspace-relative directory path. Defaults to the current workspace directory."
                        }
                    }
                }),
            });
        }

        if self.config.tools.screenshot && !self.client_handler.is_desktop() {
            tools.push(ToolInfo {
                name: "portal_screenshot".to_string(),
                description: "Capture the screen or a rectangular region to a PNG file".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Output file path (relative to workspace). Defaults to '.screenshots/capture-<timestamp>.png'"
                        },
                        "region": {
                            "type": "string",
                            "description": "Capture region: 'full' (entire screen) or 'x,y,w,h' (rectangle). Default: 'full'"
                        },
                        "display": {
                            "type": "integer",
                            "description": "macOS display number (0-indexed). Omit for the main display."
                        }
                    }
                }),
            });
        }

        if self.config.tools.search {
            tools.push(ToolInfo {
                name: "portal_search".to_string(),
                description: "Search source files under the workspace with Rust regex. Skips common dependency/build directories by default; include_ignored=true opts in. Returns bounded matches, scan counts and truncation status.".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "include_ignored": {"type":"boolean","description":"Include common dependency/build directories (.git, node_modules, target, dist, build, .next, .venv, venv, __pycache__). Default false; explicit search roots are always included."},
                        "pattern": {
                            "type": "string",
                            "description": "Rust regex pattern to match against each line"
                        },
                        "path": {
                            "type": "string",
                            "description": "Absolute or workspace-relative directory/file to search (default: workspace); broad searches omit sensitive files in restricted modes"
                        },
                        "max_matches": {
                            "type": "integer",
                            "description": "Maximum matches to return (default 200, max 2000)"
                        }
                    },
                    "required": ["pattern"]
                }),
            });
        }

        tools.push(ToolInfo {
            name: "portal_oauth_authorize".to_string(),
            description: "Start OAuth Authorization Code + PKCE flow. Opens browser for user authorization and returns tokens.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string", "enum": ["openai"], "description": "OAuth provider" },
                    "timeout_secs": { "type": "integer", "description": "Timeout in seconds (default 120)", "default": 120 }
                },
                "required": ["provider"]
            }),
        });

        #[cfg(target_os = "macos")]
        tools.push(ToolInfo {
            name: "portal_permissions".to_string(),
            description: "Check this running Portal process's macOS screen recording, accessibility and input monitoring permissions without prompting or changing grants. Use before and after an upgrade; kit permissions are separate.".to_string(),
            input_schema: serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false}),
        });

        // Always include tools_reload
        tools.push(ToolInfo {
            name: "portal_tools_reload".to_string(),
            description: "Load/discover or reload custom tools from workspace/tools/mcp.toml. In restricted modes these servers do not start automatically: request this tool and user approval first. Kit changes use portal_kits_reload. Connected clients are notified; Portal stays running.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {},
                "required": []
            }),
        });

        if self.restart_supported {
            tools.push(ToolInfo {
                name: "portal_restart".to_string(),
                description: "Gracefully exit Portal after returning a response so its OS supervisor can restart it with the same name. For kit changes use portal_kits_reload.".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {},
                    "required": []
                }),
            });
        }

        // Only advertise the sub-agent when it can actually run: a being should
        // never be offered a tool that fails on every call. The one exception
        // is setup, which is how a missing pi gets installed.
        if self.subagent.is_available() {
            // Connected desktop chats hand off to SBS. Keep the wait RPC callable
            // for existing synchronous clients without offering it to the chat model.
            let callback_chat = self.client_handler.is_desktop() && self.callback.config().is_some();
            tools.extend(subagent::list_tools().into_iter().filter(|tool|
                !callback_chat || tool.name != "portal_subagent_wait"));
        } else if self.subagent.setup_offered() {
            tools.push(subagent::setup_tool());
        }

        if self.config.kits_enabled {
            tools.push(ToolInfo {
                name: "portal_kits_status".into(),
                description: "Read cached kit configuration requirements, missing credentials and process status without scanning or reloading. Returns variable names and configured flags, never credential values. Service authorization is checked by each kit.".into(),
                input_schema: serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false}),
            });
            tools.push(ToolInfo {
                name: "portal_kits_setup".into(),
                description: "Read one installed kit's cached runtime, dependencies, installation instructions and available auth methods (environment credentials, credential files or kit-managed OAuth/device/CLI login). Returns setup tool names and missing requirements, never local credential values. Does not execute setup steps or grant service access.".into(),
                input_schema: serde_json::json!({"type": "object", "properties": {"kit": {"type": "string", "description": "Installed kit name"}}, "required": ["kit"], "additionalProperties": false}),
            });
            tools.push(ToolInfo {
                name: "portal_kits_reload".into(),
                description: "Reload kit code, manifests and credentials without restarting Portal. Pass kit to change only that kit, or omit to discover and reload all. Managed tools may be interrupted. Check the destination for effects of calls already submitted. Returns configuration status.".into(),
                input_schema: serde_json::json!({"type": "object", "properties": {"kit": {"type": "string", "description": "Optional installed kit name to reload"}}, "additionalProperties": false}),
            });
            tools.push(ToolInfo {
                name: "portal_kit_usage".to_string(),
                description: "Returns accumulated call counts per kit since last drain, then resets counters to zero".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {},
                    "required": []
                }),
            });
        }

        for tool in &mut tools {
            if matches!(tool.name.as_str(), "portal_file_list" | "portal_search" | "portal_exec") {
                tool.description.push(' ');
                tool.description.push_str(PROJECT_SCOPE_HINT);
            }
        }
        tools
    }

    /// Execute a tool call (built-in or custom)
    #[cfg(test)]
    pub async fn call(&self, tool_name: &str, arguments: Value) -> Result<Value> {
        self.call_with_scene(tool_name, arguments, None).await
    }

    pub(crate) async fn call_from_rpc(
        &self, name: &str, args: Value, scene: Option<&str>, meta: &Value, rpc: u64,
    ) -> Result<Value> {
        let Some(store) = self.client_handler.permissions() else {
            return self.call_with_scene(name, args, scene).await;
        };
        let local_effect = matches!(name,
            "portal_file_write" | "portal_file_copy" | "portal_file_edit" | "portal_file_read"
            | "portal_file_list" | "portal_search" | "portal_exec" | "portal_subagent_spawn"
            | "portal_tools_reload" | "portal_screenshot" | "portal_work" | "portal_client" | "portal_web_fetch")
            || is_device_tool(name)
            || name == "portal_process"
            || (name == "portal_subagent_control" && matches!(args["action"].as_str(), Some("continue" | "retry" | "steer" | "follow_up")))
            || !name.starts_with("portal_");
        if !local_effect { return self.call_with_scene(name, args, scene).await; }
        anyhow::ensure!(self.authenticated_relay, "Managed chat operations require an authenticated Relay");
        let binding = store.chats.bind(scene, meta, rpc)?;
        // call_with_submission fills an omitted scene. Preserve an explicit
        // value so the spawn handler can reject conflicting routing.
        let mut host = self.clone();
        host.chat = Some(binding);
        host.call_with_scene(name, args, scene).await
    }

    async fn confirm_request(
        &self, name: &str, args: &Value, scene: Option<&str>,
    ) -> Result<()> {
        let (Some(binding), Some(store)) = (&self.chat, self.client_handler.permissions()) else {
            return Ok(());
        };
        if !binding.manual { return Ok(()); }
        let effect = match name {
            "portal_file_read" | "portal_file_list" | "portal_search" => "read",
            "portal_file_edit" | "portal_file_write" | "portal_file_copy" => "write",
            "portal_process" | "portal_exec" => "command",
            "portal_subagent_spawn" | "portal_subagent_control" => "dispatch",
            "portal_work" => "work",
            "portal_client" if args["capability"] == "work" => "work",
            name if is_device_tool(name) || name == "portal_screenshot" => "device",
            _ => "external",
        };
        let mode = store.access_mode();
        let mut access = store.watch_access(mode)?;
        let review = serde_json::json!({"verifySource":binding.id,
            "summary":binding.summary,"effect":effect,"full":mode.full}).to_string();
        tokio::select! {
            biased;
            _ = access.changed() => anyhow::bail!("Chat review expired"),
            reviewed = store.chats.verify_source(binding, mode.revision,
                self.client_handler.handle_client_command("security-approve",&review,scene)) => reviewed?,
        }
        store.watch_access(mode)?;
        anyhow::ensure!(store.chats.current(binding), "Chat request changed");
        Ok(())
    }

    pub async fn call_with_scene(
        &self,
        tool_name: &str,
        arguments: Value,
        scene_id: Option<&str>,
    ) -> Result<Value> {
        self.call_with_submission(tool_name, arguments, scene_id, Default::default()).await
    }

    pub(crate) async fn call_with_submission(
        &self,
        tool_name: &str,
        arguments: Value,
        scene_id: Option<&str>,
        submission: crate::subagent::work::WorkSubmission,
    ) -> Result<Value> {
        let store = self.client_handler.permissions();
        // Retired device RPCs must not fall through to external tool approval.
        anyhow::ensure!(!matches!(tool_name, "portal_clipboard" | "portal_browser_selection"),
            "Unknown tool: {}", tool_name);
        // Legacy capture has no user-selected target or per-use consent.
        anyhow::ensure!(tool_name != "portal_screenshot" || !self.client_handler.is_desktop(),
            "Desktop capture requires a user-selected target");
        if is_device_tool(tool_name) {
            let store = store.context("Managed device permissions required")?;
            // Only the engine supplies identity, scene and the text shown on the
            // consent card. Task calls never borrow a concurrent chat submission.
            let (id, source_text, manual, task, access) = if let Some(delivery) = &self.delivery {
                let source = delivery.device_task(scene_id).context("Device task ended")?;
                (source.task_id.as_str(), source.brief.as_str(), false, true,
                    delivery.access.as_ref().context("Device task ended")?)
            } else {
                let chat = self.chat.as_ref().context("An active chat submission is required")?;
                (chat.id.as_str(), chat.summary.as_str(), chat.manual, false, &chat.access)
            };
            let mut stopped = access.device_stopped.lock().await;
            anyhow::ensure!(!*stopped, device_tools::STOP);
            anyhow::ensure!(store.device_source_active(id), "Device task ended");
            // A refusal, failed check, cancellation or uncertain effect closes this
            // device sequence. A second RPC must not reopen it under another name.
            *stopped = true;
            let policy = store.devices()?;
            let (route, arguments) = device_tools::resolve(
                tool_name, arguments, source_text, &store.device_place, &policy.enabled,
            )?;
            let tool_name = route.wire;
            let capability = route.capability;
            let summary: String = source_text.chars().take(160).collect();
            let request = serde_json::json!({"id":id,"summary":summary,"manual":manual,"task":task,"tool":tool_name,
                "extensions":system_copy::extensions(capability),
                "revision":policy.revision,"arguments":arguments});
            let status = self.client_handler.handle_client_command("device-action",&request.to_string(),scene_id).await?;
            // Neither file bytes, names nor selected text belong in Relay tool results.
            let text = match status.as_str() {
                "configured" if matches!(tool_name, DESKTOP_ACTION | system_copy::TOOL) => "Permission preference confirmed. Nothing was accessed or sent. Do not execute a task.",
                "configured-saved" if matches!(tool_name, DESKTOP_ACTION | system_copy::TOOL) => "Permission preference saved. Nothing was accessed or sent. Do not execute a task.",
                "skipped-saved" if matches!(tool_name, DESKTOP_ACTION | system_copy::TOOL) => "Permission saved. This step was skipped. Nothing was added. Do not ask again. Continue independent steps.",
                "draft-saved" if matches!(tool_name, DESKTOP_ACTION | system_copy::TOOL) => "Permission saved. Added to the local draft. Nothing was sent. Wait for the user to submit it.",
                "draft" => "Added to the local draft. Nothing was sent. Wait for the user to submit it.",
                "skipped" => "This step was skipped. Nothing added. Do not ask again. Continue independent steps.",
                "clicked" if tool_name == DESKTOP_ACTION => "Clicked once inside the chosen editor.",
                "inserted" if tool_name == DESKTOP_ACTION => "Inserted the reviewed text once. No save or submission was requested.",
                "unverified" if tool_name == DESKTOP_ACTION => "The effect is unconfirmed. Have the user check the document. Do not retry.",
                "scrolled" if tool_name == DESKTOP_ACTION => "Moved the selected document once.",
                _ => anyhow::bail!("Unexpected device response"),
            };
            let changed = matches!(status.as_str(), "configured-saved" | "draft-saved" | "skipped-saved");
            anyhow::ensure!(store.devices()?.revision == policy.revision + i64::from(changed), "Device permissions changed");
            *stopped = matches!(status.as_str(), "skipped" | "skipped-saved" | "unverified");
            return Ok(serde_json::json!({"content":[{"type":"text","text":text}]}));
        }
        let capability = if matches!(tool_name, "portal_client" | "portal_work") {
            anyhow::ensure!(self.client_handler.is_desktop(), "Desktop client unavailable");
            if tool_name == "portal_client" && arguments.as_object().is_some_and(|args| args.is_empty()) {
                let result = serde_json::json!({"capabilities":client::CLIENT_CAPABILITIES});
                return Ok(serde_json::json!({"content":[{"type":"text","text":result.to_string()}]}));
            }
            if tool_name == "portal_client" && arguments == serde_json::json!({"operation":"/help"}) {
                let tools: Vec<_> = self.list_builtin_tools().into_iter().map(|tool| tool.name).collect();
                let result = serde_json::json!({
                    "services": {
                        "scene": "Conversation management: portal_client with capability=scene. Use operation=scene.create.help for field details.",
                        "context": "Recent messages: if listed, portal_exec with command @context [scene_id]. Defaults to the calling scene.",
                        "plugins": "Discover enabled plugins available to Being: if listed, portal_exec with command @plugins.",
                        "files": "Use the listed portal_file_* tools for local files within the permitted workspace. There is no file deletion tool. Ask the user to verify the path and recovery options and remove the file manually in their file manager.",
                        "sending": "System selections only add to a local draft. Desktop provides no built-in mail sender. For Town, ask the user to review and send the final text in the Town composer. If the sender, recipients, full message or attachments cannot be verified, keep the draft and ask the user to check and send it in the original app. Never report a draft as sent.",
                        "web": "If listed, portal_web_fetch reads public URLs without local credentials.",
                        "subagent": format!("If listed, portal_subagent_spawn accepts self-contained tasks with the originating scene_id. {}", subagent::TASK_SCOPE),
                        "work": "Goals, tasks, execution and delivery: portal_work with {} for help. Reuse the existing task and session for follow-ups.",
                        "connector": "Search Being Home with kit_search_tools using the exact export without the app prefix and effect=write for changes. If no tool is callable, check diagnostics.enablement or kit_list_installed. Pass installation_id, component_id, connection_id and export to Home's kit_prepare_tool_enablement. On confirmation_required wait for user confirmation, then rediscover tools. Do not request enablement again for the same installation, account and tool while confirmation is pending. Verify uncertain writes before retrying."
                    },
                    "built_in_tools": tools,
                    "scope": "Listed tools reflect this Portal's configuration. Service access, local permissions and user approval still apply."
                });
                return Ok(serde_json::json!({"content":[{"type":"text","text":result.to_string()}]}));
            }
            let fixed_capability = (tool_name == "portal_work").then_some("work");
            Some(client::capability_command(arguments.clone(), fixed_capability)?)
        } else { None };
        let mut commands = self.commands.subscribe();
        let exec_enabled = *commands.borrow();
        let process_task = self.chat.as_ref().map(|chat| chat.id.as_str());
        if tool_name == "portal_process" && arguments["action"] != "list" {
            if let Some(session) = arguments["session_id"].as_str() {
                self.process_manager.check_session(session, process_task).await?;
            }
        }
        let submits_command = tool_name == "portal_exec" || (tool_name == "portal_process" && arguments["action"] == "write");
        match tool_name {
            "portal_exec" => anyhow::ensure!(exec_enabled, "Execution tools are disabled"),
            "portal_process" if !exec_enabled => anyhow::ensure!(
                self.client_handler.is_desktop() && arguments["action"].as_str().is_some_and(|action| process::SESSION_ACTIONS.contains(&action)),
                "Execution tools are disabled"
            ),
            "portal_file_read" | "portal_file_write" | "portal_file_edit" | "portal_file_list" | "portal_file_copy" => anyhow::ensure!(self.config.tools.file, "File tools are disabled"),
            "portal_search" => anyhow::ensure!(self.config.tools.search, "Search is disabled"),
            "portal_web_fetch" => anyhow::ensure!(self.config.tools.web_fetch, "Web fetch is disabled"),
            _ => {},
        }
        let mut changes = self.subscribe_tools_changed();
        let local = self.external_permit(tool_name).await?;
        let reload = if self.legacy_tools.is_some() && tool_name=="portal_tools_reload" {
            Some(self.reload_scope().await?)
        } else {None};
        let managed = store.is_some() && (self.delivery.is_some() || self.chat.is_some());
        let mut invocation_config = self.config.clone();
        if let (Some(chat), Some(store)) = (&self.chat, store) {
            if matches!(tool_name, "portal_exec" | "portal_file_read" | "portal_search" | "portal_file_list" | "portal_file_write" | "portal_file_edit") {
                if let Some(root) = chat.access.directory.current(store, None)? {
                    invocation_config.security.workspace_root = root.to_owned();
                }
            }
        } else if let (Some(delivery), Some(store)) = (&self.delivery, store) {
            if tool_name == "portal_exec" {
                let cwd = arguments["workdir"].as_str().map(std::path::Path::new);
                if let Some(project) = delivery.project(store, cwd)? {
                    if cwd.is_none_or(|dir| !dir.is_absolute() || dir.canonicalize().is_ok_and(|dir| dir.starts_with(&project))) {
                        invocation_config.security.workspace_root = project;
                    }
                }
            } else if matches!(tool_name, "portal_file_read" | "portal_search" | "portal_file_list" | "portal_file_write" | "portal_file_edit") {
                if let Some(project) = delivery.project(store, None)? {
                    invocation_config.security.workspace_root = project;
                }
            }
        }
        invocation_config.tools.exec = exec_enabled;
        if self.client_handler.is_desktop() && invocation_config.security.permission_mode == crate::config::PermissionMode::FullAccess {
            invocation_config.security.permission_mode = crate::config::PermissionMode::Supervised;
        }
        let mut plan = security::plan(&invocation_config, tool_name, &arguments, self.client_handler.is_desktop())?;
        let site_review = if tool_name == "portal_web_fetch" && plan.decision != security::Decision::Deny {
            anyhow::ensure!(arguments["url"].as_str().is_some_and(web::is_safe_url), "URL is not allowed");
            self.review_public_read(&arguments["url"], scene_id).await?
        } else { None };
        if site_review.is_some() { plan.decision = security::Decision::Allow; }
        // Only authenticated chat and task calls can use Desktop resource grants.
        if !managed && self.client_handler.is_desktop() && plan.impact == crate::permissions::Impact::Modify {
            plan.decision = security::Decision::Confirm;
        }
        // Resolve desktop aliases once. Only the desktop's own Work parser
        // can return documentation. A preview is never permission to execute.
        let desktop_command = match tool_name {
            "portal_work" | "portal_client" => capability.as_deref(),
            "portal_exec" => arguments["command"].as_str(),
            _ => None,
        }.and_then(client::parse_command).map(|(verb, args)| (verb.to_owned(), args.trim().to_owned()));
        // Only an authenticated local invocation can use this subject's mode.
        // Build the normal plan first so aliases and exact-impact confirmations
        // are never confused with an unrestricted shell.
        let mode_store = store.filter(|_| managed && self.client_handler.is_desktop()
            && invocation_config.security.permission_mode == crate::config::PermissionMode::Supervised
            && desktop_command.is_none() && (submits_command || plan.file.is_some())
            && !matches!(plan.decision, security::Decision::Deny | security::Decision::Confirm));
        let initial_mode = store.map(|s| s.access_mode());
        let mut host_mode = initial_mode.filter(|m| mode_store.is_some() && m.full);
        if let (Some(chat), Some(store), Some((verb, args))) = (&self.chat, store, &desktop_command) {
            if verb == "work" && plan.decision == security::Decision::Ask && self.client_handler.is_desktop() {
                let preview = self.client_handler.handle_client_command("work-inspect", args, scene_id).await?;
                let preview: Value = serde_json::from_str(&preview).context("Invalid Work inspection")?;
                anyhow::ensure!(store.chats.current(chat), "Chat request changed before review");
                if let Some(help) = preview["help"].as_str() {
                    return Ok(serde_json::json!({"content":[{"type":"text","text":help}]}));
                }
                // Only the resource owner can resolve the exact scope and impact.
                // One reviewed dispatch returns a terminal result, never a permit.
                let command = preview["command"].as_str().context("Update Desktop to review Work operations")?;
                let reviewed = store.chats.review(chat, ("work", command), async {
                    let request = |field: &str| -> Result<String> {
                        let body = serde_json::to_string(&serde_json::json!({
                            (field):command, "id":chat.id, "manual":chat.manual, "summary":chat.summary,
                            "combineReview":field == "internalCommand",
                        }))?;
                        anyhow::ensure!(body.len() <= APPROVAL_LIMIT, "Work review too large");
                        Ok(body)
                    };
                    // Desktop can bind an internal workflow to the live submission
                    // without granting any file access or confirming its source for
                    // other tools. Only an explicit null means nothing was executed.
                    let mode = store.access_mode();
                    if let Some(pending) = store.chats.pending_source(chat, mode.revision).await? {
                        let body = request("internalCommand")?;
                        let reply = self.client_handler.handle_client_command("work-review", &body, scene_id).await?;
                        let result: Value = serde_json::from_str(&reply)?;
                        if result["denied"] == true { return Ok("deny".into()); }
                        match result.get("text") {
                            Some(Value::String(text)) => {
                                // Only an explicit combined user decision can confirm the
                                // source. Silent orchestration has no effect on other tools.
                                if result["confirmed"] == true { pending.resolve(mode.revision, true)?; }
                                return Ok(text.clone());
                            },
                            Some(Value::Null) => {}
                            _ => anyhow::bail!("Invalid internal Work response"),
                        }
                        drop(pending);
                        self.confirm_request(tool_name, &arguments, scene_id).await?;
                    }
                    let request = request("command")?;
                    let result = self.client_handler.handle_client_command("work-review", &request, scene_id).await?;
                    if result == r#"{"cancelled":true}"# { return Ok("deny".into()); }
                    Ok(result)
                });
                let text = tokio::select! {
                    biased;
                    _ = commands.changed(), if submits_command => anyhow::bail!("Command permission changed. Check Work before retrying."),
                    answer = reviewed => answer?,
                };
                anyhow::ensure!(text != "deny", "Work operation denied by user. Do not retry or ask again in this request.");
                anyhow::ensure!(store.chats.current(chat), "Chat changed. Check Work before retrying.");
                return Ok(serde_json::json!({"content":[{"type":"text","text":text}]}));
            }
        }
        if plan.create_only && !(store.is_some() && self.delivery.is_some()) {
            if let Some(path) = &plan.file {
                anyhow::ensure!(!path.try_exists()?, "File already exists. Choose a new destination.");
            }
        }
        let mut scoped_revision = None;
        let mut offline_directory = None;
        let mut offline_target = None;
        let mut configured_project = None;
        let mut file_rule = None;
        if let (Some(store), Some(path)) = (store, plan.file.as_deref()) {
            use crate::permissions::{Decision, Impact};
            store.check_path(path)?;
            if plan.create_only {
                if let Some(delivery) = &self.delivery {
                    return delivery.request_file(store, path, arguments,None).await;
                }
            }
            scoped_revision = Some(store.current_revision()?);
            let impact = if tool_name == "portal_file_copy" { Impact::Read } else { plan.impact };
            let choice = store.evaluate_mode(path, impact, host_mode.is_some())?;
            // A narrower built-in operation can use the same offline workspace
            // boundary. Keep narrower rules and protected targets separate.
            if self.chat.is_some() && choice != Some(Decision::Deny) && impact != Impact::ProtectedReplace
                && tool_name != "portal_file_copy"
                && !file::sensitive_read(&invocation_config, path)?
            {
                let root = file::canonical_workspace_root(&invocation_config)?;
                if path.is_file() && tool_name != "portal_file_list" {
                    file_rule = impact.file_rule();
                }
                let configured = if choice.is_some() { store.configured_folder(path)? } else { None };
                let configured = match configured {
                    Some(folder) if !root.starts_with(&folder) && store.project_candidate(&folder)? => Some(folder),
                    _ => None,
                };
                if choice == Some(Decision::Allow) {
                    plan.decision = Decision::Allow;
                    // A saved read can be the first step of a project task. Resolve later
                    // relative calls just as if this task had accepted a folder card.
                    if let (Some(folder), Some(chat)) = (configured, &self.chat) {
                        if exec::ProjectDirectory::proposal(path, &chat.summary) == Some(folder.as_path()) {
                            configured_project = Some(exec::sandbox_boundary(&folder, &folder)?);
                        }
                    }
                } else if let Some(folder) = configured.filter(|dir| path != dir) {
                    offline_directory = Some(serde_json::json!({"workdir":folder}));
                    invocation_config.security.workspace_root = folder;
                } else if path.starts_with(&root) {
                    let folder = if path.is_dir() { Some(path) } else { path.parent() };
                    if let Some(folder) = folder.filter(|p| p.is_dir()) {
                        offline_directory = Some(serde_json::json!({"workdir":folder}));
                    }
                } else {
                    offline_target = Some(path.to_owned());
                }
            }
            if choice==Some(Decision::Deny) {
                plan.decision=Decision::Deny;
            } else if plan.decision==Decision::Allow && (choice==Some(Decision::Ask)
                || self.delivery.is_some() || (choice.is_none() && impact==Impact::Read && self.chat.is_some())) {
                plan.decision=Decision::Ask;
            }
        }
        if self.chat.is_some() && tool_name == "portal_subagent_control"
            && arguments["action"] == "retry" && plan.decision == security::Decision::Allow {
            plan.decision = security::Decision::Ask;
        }
        let replacement = plan.decision == security::Decision::Confirm;
        let reviewed = if matches!(plan.decision, security::Decision::Ask | security::Decision::Confirm)
            || (plan.decision == security::Decision::Allow && plan.impact == crate::permissions::Impact::Modify) {
            plan.file.as_deref().map(|path| file::ReviewedTarget::capture(path, plan.create_only)).transpose()?
        } else { None };
        let destination = if tool_name == "portal_file_copy" && plan.decision == security::Decision::Ask {
            Some(file::copy_target(&invocation_config, plan.file.as_deref().context("Missing copy source")?, &arguments)?)
        } else { None };
        if let (Some(store), Some(target)) = (store, destination.as_deref()) {
            store.check_path(target)?;
            anyhow::ensure!(store.evaluate_mode(target, crate::permissions::Impact::Create, host_mode.is_some())? != Some(security::Decision::Deny),
                "Destination is prohibited");
        }
        // Copying needs both the source read and the exclusive destination create.
        // A project grant alone never allows a write outside the project.
        if let (Some(store), Some(scene), Some(source), Some(target)) = (store, scene_id, &plan.file, &destination) {
            if let Some(access) = self.chat.as_ref().map(|chat| &chat.access)
                .or_else(|| self.delivery.as_ref().and_then(|delivery| delivery.access.as_ref())) {
                if !file::sensitive_read(&invocation_config, source)?
                    && access.covers_file(store, scene, source, crate::permissions::Impact::Read).await?
                    && access.covers_file(store, scene, target, crate::permissions::Impact::Create).await? {
                    plan.decision = security::Decision::Allow;
                }
            }
        }
        if matches!(plan.decision,security::Decision::Ask|security::Decision::Confirm) {
            if let (Some(store),Some(delivery),Some(path))=(store,&self.delivery,plan.file.as_deref()){
                let existing=crate::permissions::Existing::capture(tool_name,path,destination,plan.impact)?;
                return delivery.request_file(store,path,arguments,Some(existing)).await;
            }
        }
        if host_mode.is_some() {
            plan.decision = security::Decision::Allow;
        }
        let reviewed_destination = destination.as_deref()
            .map(|path| file::ReviewedTarget::capture(path, true)).transpose()?;
        let mut arguments = arguments;
        if let Some(operation) = &local {
            self.verify_installation(operation.kit.then_some(operation.app.as_str()), &operation.permit).await?;
            if operation.kit {
                crate::kits::manager::coerce_kit_arguments(&mut arguments, &operation.tool.input_schema);
            }
        }
        if plan.create_only {
            arguments["create_only"] = Value::Bool(true);
        }
        // Classify once after routing, validation and argument normalization.
        // Both chat and delegated executions use the same task-owned decisions.
        let access = self.chat.as_ref().map(|chat| &chat.access)
            .or_else(|| self.delivery.as_ref().and_then(|delivery| delivery.access.as_ref()));
        let operation = match (store, access, scene_id, &plan.decision) {
            (Some(store), Some(access), Some(scene), security::Decision::Ask) => {
                let limit = security::task_read_limit(tool_name, &mut arguments)?;
                let contract = local.as_ref().map(|op| (
                    op.kit, &op.app, &op.permit, &op.tool.name, &op.tool.input_schema, &op.tool.description,
                ));
                if contract.is_some() || limit.is_some() {
                    let inputs = if tool_name == "portal_web_fetch" { &arguments["url"] } else { &arguments };
                    Some(crate::permissions::operations::Operation::new(
                        store, self.chat.as_ref(), &access.operations, scene,
                        &invocation_config.security.workspace_root, (tool_name, contract, inputs), limit,
                    )?)
                } else { None }
            }
            _ => None,
        };
        // Desktop owns Work registrations. Resolve an external project only
        // for this authenticated submission and verify its physical boundary
        // here. Registration alone never satisfies the approval below.
        let mut standalone = false;
        if let (Some(chat), Some(store), Some(scene)) = (&self.chat, store, scene_id) {
            if plan.decision == security::Decision::Ask && self.client_handler.is_desktop()
                && cfg!(any(windows, target_os = "macos"))
            {
                if tool_name == "portal_exec" && desktop_command.is_none() {
                    if let Some(directory) = arguments["workdir"].as_str().map(std::path::Path::new)
                        .filter(|path| path.is_absolute())
                    {
                        let directory = directory.canonicalize()?;
                        if !directory.starts_with(file::canonical_workspace_root(&invocation_config)?) {
                            offline_target = Some(directory);
                        }
                    }
                }
                if let Some(target) = offline_target {
                    let request = serde_json::json!({
                        "target":target,"subject":store.subject(),"submission":chat.id,"manual":chat.manual
                    });
                    let root = self.client_handler.handle_client_command(
                        "sandbox-project", &request.to_string(), Some(scene)
                    ).await?;
                    anyhow::ensure!(store.chats.current(chat), "Chat request changed before review");
                    if root.is_empty() {
                        if let Some(folder) = exec::ProjectDirectory::proposal(&target, &chat.summary) {
                            if !file::canonical_workspace_root(&invocation_config)?.starts_with(folder)
                                && store.project_candidate(folder)?
                                && (tool_name != "portal_file_write"
                                    || file::validate_write_components(target.strip_prefix(folder)?).is_ok()) {
                                if plan.file.is_some() {
                                    offline_directory = Some(serde_json::json!({"workdir":folder}));
                                }
                                invocation_config.security.workspace_root = folder.to_owned();
                                standalone = true;
                            }
                        }
                    } else {
                        let root = std::path::Path::new(&root).canonicalize()?;
                        anyhow::ensure!(root.is_dir() && root.parent().is_some() && target.starts_with(&root),
                            "Project directory changed before review");
                        if plan.file.is_some() {
                            if tool_name != "portal_file_write" ||
                                file::validate_write_components(target.strip_prefix(&root)?).is_ok()
                            {
                                offline_directory = Some(serde_json::json!({"workdir":root}));
                                invocation_config.security.workspace_root = root;
                            }
                        } else {
                            invocation_config.security.workspace_root = root;
                        }
                    }
                }
            }
        }
        if let (Some(store), Some(target), Some(_)) = (store, &plan.file, &offline_directory) {
            let root = file::canonical_workspace_root(&invocation_config)?;
            if !store.directory_review(&root, target)? {
                offline_directory = None;
                standalone = false;
            }
        }
        // A directory grant only covers a mount the standard sandbox can enforce.
        // Check before requesting consent, and again after any asynchronous review.
        let sandbox_store = store.filter(|_| tool_name == "portal_exec"
            && desktop_command.is_none() && host_mode.is_none()
            && plan.decision != security::Decision::Deny);
        // The shell must be confined to the configured directory, not just started there.
        // Both chat and Pi pass through this point after resolving their actual project.
        if let Some(store) = sandbox_store.filter(|_| managed && self.client_handler.is_desktop()) {
            if let Some(cwd) = arguments["workdir"].as_str() {
                let root = file::canonical_workspace_root(&invocation_config)?;
                let dir = root.join(cwd).canonicalize()?;
                if let Some(folder) = store.configured_folder(&dir)? {
                    if folder != root && !root.starts_with(&folder) && store.project_candidate(&folder)? {
                        invocation_config.security.workspace_root = folder;
                        arguments["workdir"] = serde_json::to_value(dir)?;
                    }
                }
            }
        }
        let mount = sandbox_store.map(|s|
            s.check_sandbox(&invocation_config.security.workspace_root)).transpose()?;
        let mut mount_revision = mount.map(|(revision, _)| revision);
        let sandbox_args = offline_directory.as_ref().unwrap_or(&arguments);
        let mut sandbox = if (offline_directory.is_some() || tool_name == "portal_exec" && desktop_command.is_none())
            && cfg!(any(windows, target_os = "macos")) && self.client_handler.is_desktop()
            && store.is_some() && (self.chat.is_some() || (self.delivery.is_some() && scene_id.is_some()))
            && plan.decision == security::Decision::Ask
        {
            Some(exec::sandbox_scope(&invocation_config, sandbox_args)?)
        } else { None };
        if sandbox.is_some() && mount.is_some_and(|(_, writable)| writable) {
            plan.decision = security::Decision::Allow;
        }
        let mut upgrade = None;
        if let (Some(boundary), Some(store), security::Decision::Ask) = (&mut sandbox, store, &plan.decision) {
            upgrade = store.folder_upgrade(&invocation_config.security.workspace_root)?;
            if upgrade.is_some() { boundary["upgradeRead"] = Value::Bool(true); }
        }
        // When there is no directory boundary, share only this exact file.
        // Serialize concurrent calls before rechecking the rule saved by the first.
        let mut file_choice = None;
        if let (Some(rule), None, Some(store), Some(chat), Some(path), Some(mode)) =
            (file_rule, &sandbox, store, &self.chat, plan.file.as_deref(), initial_mode)
        {
            if plan.decision == security::Decision::Ask && !mode.full {
                use crate::permissions::Decision;
                let choices = chat.access.files.lock().await;
                store.watch_access(mode)?;
                let revision = store.current_revision()?;
                let mut entry = store.inspect(path)?;
                entry.rule = Some(rule);
                let current = store.evaluate(path, plan.impact)?;
                if current == Some(Decision::Allow) || choices.covers(&entry, revision, mode) {
                    plan.decision = Decision::Allow;
                    scoped_revision = Some(revision);
                } else {
                    anyhow::ensure!(Some(revision) == scoped_revision && current != Some(Decision::Deny),
                        "File permissions changed before review");
                    file_choice = Some((choices, entry, mode, revision));
                }
            }
        }
        let mut remember_file = false;
        // Resolve the real scope before asking. No file content or command is
        // delivered by planning. A saved permission alone cannot confirm origin.
        let pending_source = match (store, &self.chat, initial_mode) {
            (Some(store), Some(chat), Some(mode)) if matches!(plan.decision, security::Decision::Ask | security::Decision::Confirm) => {
                let pending = store.chats.pending_source(chat, mode.revision).await?;
                store.watch_access(mode)?;
                pending
            }
            _ => {
                if plan.decision != security::Decision::Deny {
                    self.confirm_request(tool_name, &arguments, scene_id).await?;
                }
                None
            }
        };
        let task_sandbox = match (&sandbox, store, &self.delivery, scene_id) {
            (Some(boundary), Some(store), Some(delivery), Some(_)) if self.chat.is_none() =>
                Some(exec::task_sandbox(store, delivery.task_id(), boundary)),
            _ => None,
        };
        let mut sandbox_grant = None;
        let decision = &plan.decision;
        info!(tool = tool_name, mode = ?invocation_config.security.permission_mode,
            decision = ?decision, "tool authorization");
        match decision {
            security::Decision::Allow => {},
            security::Decision::Deny => anyhow::bail!("Tool denied by permission mode; change permissions in Desktop settings if intended"),
            security::Decision::Ask | security::Decision::Confirm => {
                let resource = !replacement && (sandbox.is_some() || task_sandbox.is_some()
                    || file_choice.as_ref().is_some_and(|(_, entry, _, _)| entry.rule.is_some()));
                let request = serde_json::json!({"tool": tool_name, "arguments": approval_arguments(tool_name, &arguments, resource),
                    "resourceRevision": mount_revision.or(scoped_revision),
                    "sandbox": if self.chat.is_some() {sandbox.as_ref()} else {None},
                    "taskSandbox": &task_sandbox, "submission": sandbox.as_ref().and_then(|_| self.chat.as_ref().map(|chat| &chat.id)),
                    "taskRead": operation.is_some() && local.is_none(),
                    "scopedOperation": operation.is_some(),
                    "operationLabel": operation.as_ref().map(|op| &op.label),
                    "fileAccess": file_choice.as_ref().and_then(|(_, entry, _, _)| entry.rule),
                    "localOperation": local.as_ref().map(|op| serde_json::json!({
                        "kind": if op.kit { "kit" } else { "custom" },
                        "app": op.app, "operation": op.tool.name, "description": op.tool.description
                    })),
                    "confirmReplacement": replacement, "managedFile":scoped_revision.is_some(),
                    "managedTask": if managed { self.delivery.as_ref().map(|d|d.task_id()) } else {None},
                    "chatSource": self.chat.as_ref().map(|source|serde_json::json!({
                        "summary":source.summary,"manual":source.manual,
                        // Only an operation covered by full access can use the
                        // mode confirmation to answer its pending source check.
                        "confirmRequest":pending_source.is_some() && mode_store.is_some()
                    })),
                    "workspace": invocation_config.security.workspace_root, "destination": destination,
                    "isolation": plan.isolation, "target": plan.file, "reason": plan.reason});
                let request = serde_json::to_string(&request)?;
                anyhow::ensure!(request.len() <= APPROVAL_LIMIT, "Approval request too large; split the operation");
                let prompt = async {
                    let review = async {
                        if let (Some(task), Some(store), Some(access)) = (&task_sandbox, store, self.delivery.as_ref().and_then(|d| d.access.as_ref())) {
                            return access.review(self.client_handler.as_ref(), store, task, &self.config.security.workspace_root, &request, scene_id, false).await;
                        }
                        if let (Some(boundary), Some(store), Some(chat)) = (&sandbox, store, &self.chat) {
                            let task = exec::task_sandbox(store, &chat.id, boundary);
                            return chat.access.review(self.client_handler.as_ref(), store, &task,
                                &self.config.security.workspace_root, &request, scene_id, true).await;
                        }
                        let verb = "security-approve";
                        let ask = self.client_handler.handle_client_command(verb, &request, scene_id);
                        match &operation {
                            Some(scope) => scope.review(pending_source.is_some(), ask).await,
                            None => ask.await,
                        }
                    };
                    let (Some(store), Some(chat)) = (store, &self.chat) else { return review.await };
                    if let Some(command) = &desktop_command {
                        store.chats.review(chat, command, review).await
                    } else if let Some((_, entry, mode, revision)) = &file_choice {
                        store.chats.review(chat, entry.review_key(*revision, mode.revision), review).await
                    } else {
                        store.chats.review(chat, (tool_name, &arguments, &plan.file, &destination), review).await
                    }
                };
                let mut switched = None;
                let prompt = async {
                    // An unrelated settings change cannot answer a combined
                    // request. The displayed card returns its explicit answer.
                    if let Some(store) = mode_store.filter(|_| pending_source.is_none()) {
                        tokio::select! {
                            biased;
                            enabled = store.full_access_enabled() => {
                                switched = Some(enabled?);
                                Ok("allow-once".to_owned())
                            },
                            result = prompt => result,
                        }
                    } else { prompt.await }
                };
                let approved = if submits_command {
                    tokio::select! {
                        biased;
                        _ = commands.changed() => anyhow::bail!("Command permission changed before execution. No command or input was submitted."),
                        result = prompt => result,
                    }
                } else if local.is_some() || reload.is_some() {
                    tokio::pin!(prompt);
                    loop {
                        tokio::select! {
                            biased;
                            changed = changes.changed() => {
                                changed?;
                                anyhow::ensure!(local == self.external_permit(tool_name).await?, "Tool permission changed before submission");
                                if let Some(expected) = &reload {
                                    anyhow::ensure!(*expected == self.reload_scope().await?, "Tool permissions changed before reload");
                                }
                            }
                            answer = &mut prompt => break answer,
                        }
                    }
                } else {
                    prompt.await
                };
                match approved {
                    Ok(answer) if answer == "allow-once" => info!(tool = tool_name, allowed = true, outcome = "allowed", "tool approval resolved"),
                    Ok(answer) if file_choice.is_some() && answer == "allow-always" => remember_file = true,
                    Ok(answer) if answer == "allow-folder" && upgrade.is_some() => {
                        let store = store.context("Missing directory policy")?;
                        let revision = mount_revision.or(scoped_revision).context("Missing folder revision")?;
                        let (next, exits) = store.save_rules(revision, &[upgrade.take().unwrap()])?;
                        crate::permissions::Store::stop_report(exits).await;
                        if mount_revision.is_some() { mount_revision = Some(next); }
                        if scoped_revision.is_some() { scoped_revision = Some(next); }
                    }
                    Ok(answer) if sandbox.is_some() && uuid::Uuid::parse_str(&answer).is_ok() => {
                        sandbox_grant = Some(answer);
                    }
                    Ok(answer) if answer == "deny" => {
                        if let (Some(pending), Some(store)) = (pending_source, store) {
                            pending.resolve(store.access_mode().revision, false)?;
                        }
                        info!(tool = tool_name, allowed = false, outcome = "denied", "tool approval resolved");
                        anyhow::bail!("Tool approval denied by user; operation was not executed. Do not retry or ask again in this request. Continue independent steps.");
                    }
                    Ok(_) => anyhow::bail!("Invalid Desktop approval response; operation was not executed. Restart Desktop and retry."),
                    Err(error) => {
                        warn!(tool = tool_name, outcome = "unavailable_or_cancelled", error = %error, "tool approval unresolved");
                        return Err(error.context("Tool approval did not complete; operation was not executed"));
                    }
                }
                if let (Some(pending), Some(store)) = (pending_source, store) {
                    let mode = store.access_mode();
                    pending.resolve(mode.revision, true)?;
                    if mode.full && mode_store.is_some() { switched = Some(mode); }
                }
                if switched.is_some() { host_mode = switched; }
            }
        }
        if let Some(chat)=&self.chat {
            let active=self.client_handler.handle_client_command("chat-active",&chat.id,scene_id).await?;
            anyhow::ensure!(active == "active" && store.is_some_and(|s| s.chats.current(chat)),
                "Chat request changed. Ask the user to clarify the task in the original chat. No action was taken.");
        }
        if let (Some((mut choices, entry, mode, revision)), Some(store), None) =
            (file_choice, store, host_mode)
        {
            store.watch_access(mode)?;
            if let Some(reviewed) = &reviewed { reviewed.check(&entry.path)?; }
            if remember_file {
                let (next, exits) = store.save_rules(revision, &[entry])?;
                scoped_revision = Some(next);
                crate::permissions::Store::stop_report(exits).await;
            } else {
                choices.allow(entry, revision, mode);
            }
        }
        if let Some(scope) = &operation {
            scope.check()?;
        }
        if let (Some(store), Some(revision)) = (store, scoped_revision) {
            anyhow::ensure!(store.current_revision()? == revision, "Permissions changed. Review this file operation again.");
        }
        if let (Some(scope), Some(chat)) = (configured_project, &self.chat) {
            chat.access.directory.select(&scope, &self.config.security.workspace_root)?;
        }
        // Register before the final asynchronous grant lookup. A revocation
        // either wins that lookup or reaches the already registered command.
        let mut host_run = if let (Some(store), Some(revision), None) = (sandbox_store, mount_revision, host_mode) {
            Some(store.sandbox_run(&invocation_config.security.workspace_root, revision, sandbox_grant.clone())?)
        } else { None };
        let shared = store.zip(sandbox_grant.as_deref()).filter(|_| tool_name != "portal_exec")
            .map(|(store, id)| store.watch_sandbox(id));
        if let Some(mut scope) = sandbox {
            scope.as_object_mut().unwrap().remove("upgradeRead");
            if let Some(grant) = sandbox_grant.as_ref() {
                if let Some(task) = &task_sandbox {
                    let active = exec::task_grant(self.client_handler.as_ref(), task, scene_id,
                        store.context("Missing managed permissions")?, self.delivery.as_ref().and_then(|d| d.access.as_deref()), &self.config.security.workspace_root).await?;
                    anyhow::ensure!(active.as_deref() == Some(grant.as_str()), "Sandbox permission revoked before execution");
                } else {
                    let active = self.client_handler.handle_client_command("sandbox-active", grant, scene_id).await?;
                    anyhow::ensure!(active == "active", "Sandbox permission revoked before execution");
                }
            }
            anyhow::ensure!(scope == exec::sandbox_scope(&invocation_config, sandbox_args)?, "Sandbox directory changed before execution");
            if let (Some(store), Some(chat)) = (store, &self.chat) {
                anyhow::ensure!(store.chats.current(chat), "Chat request changed before execution");
                if standalone {
                    chat.access.directory.select(&scope, &self.config.security.workspace_root)?;
                }
            }
            if let (Some(store), Some(delivery)) = (store, &self.delivery) {
                delivery.check_workspace(store).await?;
                if let Some(access) = &delivery.access {
                    access.directory.select(&scope, &self.config.security.workspace_root)?;
                }
            }
        }
        if submits_command {
            anyhow::ensure!(!commands.has_changed()?, "Command permission changed before execution");
        }
        let effective_mode = host_mode.or(initial_mode);
        let mut input_access = None;
        if let (Some(store), Some(mode)) = (store, effective_mode) {
            if replacement || submits_command {
                let watch = store.watch_access(mode)?;
                if tool_name == "portal_process" {
                    // The input may be queued on a process that predates full access.
                    // Its own lease must remain valid while waiting for stdin too.
                    input_access = Some(watch);
                }
            }
        }
        if let (Some(store), Some(mode)) = (mode_store, host_mode) {
            if let Some(delivery) = &self.delivery { delivery.check_workspace(store).await?; }
            anyhow::ensure!(store.access_mode() == mode, "Access mode changed before execution");
            if tool_name == "portal_exec" { host_run = Some(store.host_run(mode)?); }
            invocation_config.security.permission_mode = crate::config::PermissionMode::FullAccess;
            info!(tool=tool_name, revision=mode.revision, "Using confirmed desktop full access");
        }
        // Capabilities are local to this invocation and never mutate the shared host.
        if let (Some(reviewed), Some(path)) = (&reviewed_destination, &destination) {
            reviewed.check(path)?;
        }
        if let Some(target) = plan.file {
            if let Some(reviewed) = &reviewed { reviewed.check(&target)?; }
            arguments["path"] = serde_json::to_value(&target)?;
            invocation_config.security.approved_file = Some(target);
        }
        // Reserve the diagnostic endpoint: an installed server must not replace
        // a read-only status query with an arbitrary custom or kit operation.
        if tool_name == "portal_status" {
            anyhow::ensure!(
                arguments.is_null() || arguments.as_object().is_some_and(|args| args.is_empty()),
                "portal_status takes no arguments"
            );
            if let Some(store) = store.filter(|_| self.client_handler.is_desktop()
                && (self.authenticated_relay || self.delivery.is_some())
                && invocation_config.security.permission_mode == crate::config::PermissionMode::Supervised)
            {
                let mode = store.access_mode();
                store.watch_access(mode)?;
                if mode.full {
                    invocation_config.security.permission_mode = crate::config::PermissionMode::FullAccess;
                }
            }
            return self.handle_status(&invocation_config).await;
        }
        // The Portal management namespace can never be replaced by community tools.
        if !tool_name.replace('-', "_").starts_with("portal_") {
            let kit = self.kits.resolve_tool(tool_name).await;
            let custom_matches = self.custom.tool_match_count(tool_name).await;
            anyhow::ensure!(custom_matches + usize::from(kit.is_some()) <= 1,
                "Ambiguous external tool name; rename the conflicting custom/kit tool before calling it");
            anyhow::ensure!(local == self.external_permit(tool_name).await?, "Tool permission changed before submission");
            let permit = local.as_ref().map(|op| op.permit.as_str());
            if let Some(stamp)=permit{
                self.verify_installation(kit.as_ref().map(|(name,_)|name.as_str()),stamp).await?;
            }
            let custom = self.custom.has_tool(tool_name).await;
            if let Some(scope) = &operation { scope.check()?; }
            let can_submit = || operation.as_ref().is_none_or(|scope| scope.check().is_ok());
            let result=if custom {
                self.custom.call(tool_name, arguments, local.as_ref(), can_submit).await?
            }else if let Some((kit_name, real_tool_name)) = kit {
                self.kits.call_permitted(&kit_name, &real_tool_name, arguments, permit, can_submit).await?
            }else{anyhow::bail!("Unknown tool: {}", tool_name)};
            anyhow::ensure!(self.external_permit(tool_name).await.is_ok_and(|current| current == local),
                "Tool permission changed after submission. Effects unconfirmed. Check the destination before retrying.");
            return Ok(result);
        }

        let commit = file::Commit {
            shared,
            delivery: self.delivery.as_ref(),
            scope: store.zip(scoped_revision),
            mode_revision: effective_mode.map(|mode| mode.revision),
            chat: self.chat.as_ref(),
        };
        // Built-in tools
        match tool_name {
            "portal_file_copy" => file::copy(&invocation_config, arguments, destination.as_deref(), reviewed_destination.as_ref(), &commit).await,
            "portal_work" | "portal_client" | "portal_exec" => {
                if let Some((verb, args)) = &desktop_command {
                    anyhow::ensure!(!matches!(verb.as_str(),"security-approve" | "chat-active" | "device-action"), "Reserved client command");
                    let text = self
                        .client_handler
                        .handle_client_command(verb, args, scene_id)
                        .await?;
                    if let Some(scope) = &operation { scope.check()?; }
                    return Ok(serde_json::json!({"content": [{"type": "text", "text": text}]}));
                }
                anyhow::ensure!(tool_name == "portal_exec", "Invalid Desktop capability");
                if let Some(run) = &mut host_run { run.submission = process_task.map(str::to_owned); }
                exec::execute(&invocation_config, &self.process_manager, arguments, commands, host_run).await
            }
            "portal_process" if submits_command => tokio::select! {
                biased;
                _ = commands.changed() => anyhow::bail!("Command input revoked. Check the process log for any input already received. Do not replay."),
                _ = async {
                    if let Some(access) = &mut input_access { let _ = access.changed().await; }
                    else { std::future::pending::<()>().await; }
                } => anyhow::bail!("Command input revoked. Delivery may be partial. Check the process before continuing. Do not replay."),
                result = process::handle(&self.process_manager, arguments, process_task) => result,
            },
            "portal_process" => process::handle(&self.process_manager, arguments, process_task).await,
            "portal_file_read" | "portal_file_list" | "portal_search" => {
                let value = commit.read(&invocation_config, tool_name, arguments).await?;
                if let (Some(_), Some(grant)) = (&self.chat, sandbox_grant) {
                    let active = self.client_handler.handle_client_command("sandbox-active", &grant, scene_id).await?;
                    anyhow::ensure!(active == "active", "Sandbox permission revoked during read");
                    commit.check()?;
                }
                Ok(value)
            }
            "portal_file_write" => file::write_content(&invocation_config, arguments, &commit, reviewed).await,
            "portal_file_edit" => file::edit_content(&invocation_config, arguments, reviewed, &commit).await,
            "portal_screenshot" => {
                if !self.config.tools.screenshot {
                    anyhow::bail!("portal_screenshot is disabled in configuration");
                }
                screenshot::capture(&invocation_config, arguments).await
            }
            "portal_web_fetch" => {
                let check = || -> Result<()> {
                    if let Some(scope) = &operation { scope.check()?; }
                    if let Some(store) = store {
                        store.check_web(&arguments["url"], site_review)?;
                    }
                    Ok(())
                };
                check()?;
                let result = web::fetch(arguments.clone()).await?;
                check()?;
                Ok(result)
            },
            "portal_oauth_authorize" => oauth::authorize(arguments).await,
            name if subagent::is_subagent_tool(name) => {
                let mut submission = submission;
                if name == "portal_subagent_spawn" {
                    if let Some(chat) = &self.chat {
                        submission.access = Some(chat.access.delegated());
                    }
                    if let (Some(scene), Some(fields)) = (scene_id, arguments.as_object_mut()) {
                        fields.entry("scene_id").or_insert_with(|| Value::String(scene.to_owned()));
                    } else if self.client_handler.is_desktop() && !arguments.get("scene_id").is_some_and(|id|
                        id.is_null() || id.as_str().is_some_and(|value| !value.trim().is_empty())) {
                        return Ok(serde_json::json!({"isError":true,"content":[{"type":"text","text":"任务尚未派发。请用原参数重试，并传入本轮客户端场景提示里的 scene_id。仅在确实没有发起聊天的自动任务中显式传 null。"}]}));
                    }
                }
                subagent::handle_submission(&self.subagent, name, arguments, submission, scene_id).await
            }
            "portal_tools_reload" => self.handle_tools_reload(reload.as_deref()).await,
            "portal_kits_setup" => {
                if !self.config.kits_enabled {
                    anyhow::bail!("Kits are disabled in configuration");
                }
                let kit = arguments
                    .get("kit")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow::anyhow!("Missing or invalid 'kit' argument"))?;
                let setup = self.kits.setup(kit).await?;
                Ok(
                    serde_json::json!({"content": [{"type": "text", "text": serde_json::to_string(&setup)?}]}),
                )
            }
            "portal_kits_reload" | "portal_kits_status" => {
                if !self.config.kits_enabled {
                    anyhow::bail!("Kits are disabled in configuration");
                }
                if tool_name == "portal_kits_reload" {
                    let fields = arguments
                        .as_object()
                        .context("Reload arguments must be an object")?;
                    anyhow::ensure!(fields.keys().all(|key| key == "kit"),
                        "Unknown reload argument; use 'kit' to select one kit, or an empty object to reload all");
                }
                let target = match arguments.get("kit") {
                    None => None,
                    Some(Value::String(kit)) if !kit.trim().is_empty() => Some(kit.as_str()),
                    _ => anyhow::bail!("'kit' must be a nonempty kit name"),
                };
                let report = if tool_name == "portal_kits_reload" {
                    self.refresh_kits_target(true, target).await?
                } else {
                    Default::default()
                };
                let statuses = self.kits.statuses().await;
                Ok(serde_json::json!({
                    "content": [{"type": "text", "text": serde_json::to_string(&statuses)?}],
                    "structuredContent": {
                        "schema_version": 1,
                        "kits": report,
                        "statuses": statuses,
                        "portal_restart_required": false,
                        "activation": "next-tool-call",
                    }
                }))
            }
            "portal_restart" => self.handle_restart().await,
            #[cfg(target_os = "macos")]
            "portal_permissions" => Ok(permissions::status()),
            "portal_kit_usage" => {
                let counts = self.kits.drain_usage_counts().await;
                let text = serde_json::to_string(&counts)?;
                Ok(serde_json::json!({
                    "content": [{"type": "text", "text": text}]
                }))
            }
            _ => anyhow::bail!("Unknown tool: {}", tool_name),
        }
    }

    /// Request a restart; the connection handler schedules it after flushing
    /// the JSON-RPC response, never while it is still being constructed.
    async fn handle_restart(&self) -> Result<Value> {
        if !self.restart_supported {
            anyhow::bail!(
                "Portal restart is unavailable because no external supervisor is configured"
            );
        }
        let already_scheduled = self.restart_requested.swap(true, Ordering::AcqRel);

        let message = if already_scheduled {
            "Portal restart is already scheduled."
        } else {
            "Portal restart scheduled. The supervisor will relaunch it with the same name."
        };
        Ok(serde_json::json!({
            "content": [{"type": "text", "text": message}]
        }))
    }

    pub fn restart_after_response(&self) {
        if self.restart_requested.load(Ordering::Acquire) {
            let restart_notify = self.restart_notify.clone();
            tokio::spawn(async move {
                // The MCP response is flushed. Allow the WebSocket bridge to
                // forward it before the main loop shuts down the process.
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                restart_notify.notify_one();
            });
        }
    }

    /// Reload custom tools and return a short summary.
    async fn handle_tools_reload(&self,expected:Option<&[String]>) -> Result<Value> {
        let (count, names) = self.reload_custom_tools(expected).await?;
        let message = if count == 0 {
            "Reloaded. No custom tools found in workspace/tools/mcp.toml.".to_string()
        } else {
            format!("Reloaded {} custom tools: {}.", count, names.join(", "))
        };
        Ok(serde_json::json!({
            "content": [{"type": "text", "text": message}],
            "isError": false
        }))
    }
}

#[cfg(test)]
mod kit_refresh_tests {
    use super::*;
    use crate::kits::tests::TestKits;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf};

    async fn read_message(reader: &mut BufReader<ReadHalf<DuplexStream>>) -> Value {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(8), reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test]
    async fn web_search_is_not_registered_or_dispatchable() {
        let host = ToolHost::new(&PortalConfig::default());
        assert!(!host
            .list_builtin_tools()
            .iter()
            .any(|tool| tool.name == "portal_web_search"));
        let error = host
            .call("portal_web_search", serde_json::json!({"query": "test"}))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "Unknown tool: portal_web_search");
    }

    #[tokio::test]
    async fn idle_clients_receive_reload_and_partial_request_survives_notification() {
        let root = TestKits::new();
        let host = ToolHost::new(&PortalConfig {
            kits_enabled: true,
            kits_dir: Some(root.0.to_string_lossy().into_owned()),
            ..PortalConfig::default()
        });
        let mut readers = Vec::new();
        let mut writers = Vec::new();
        let mut handlers = Vec::new();
        for _ in 0..2 {
            let (client, server) = tokio::io::duplex(65536);
            let server_host = host.clone();
            handlers.push(tokio::spawn(async move {
                crate::handle_connection(server, &server_host, "test", None).await
            }));
            let (reader, mut writer) = tokio::io::split(client);
            let mut reader = BufReader::new(reader);
            writer
                .write_all(
                    b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
                )
                .await
                .unwrap();
            assert_eq!(
                read_message(&mut reader).await["result"]["capabilities"]["tools"]["listChanged"],
                true
            );
            readers.push(reader);
            writers.push(writer);
        }
        writers[0]
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,")
            .await
            .unwrap();
        let dir = root.install("jira", "PORTAL_TEST_KIT_TOKEN=private-test-value");
        host.call("portal_kits_reload", serde_json::json!({}))
            .await
            .unwrap();
        for reader in &mut readers {
            assert_eq!(
                read_message(reader).await["method"],
                "notifications/tools/list_changed"
            );
        }
        writers[0]
            .write_all(b"\"method\":\"tools/list\",\"params\":{}}\n")
            .await
            .unwrap();
        let reply = read_message(&mut readers[0]).await;
        assert_eq!(reply["id"], 2);
        assert!(reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "jira_ping"));

        // A real timer scan, with no MCP call to trigger discovery. Both idle
        // connections learn that a now-unconfigured kit is no longer callable.
        let refresh = host.start_kit_refresh_task();
        root.write_env(&dir, "");
        for reader in &mut readers {
            assert_eq!(
                read_message(reader).await["method"],
                "notifications/tools/list_changed"
            );
        }
        let status = host
            .call("portal_kits_status", serde_json::json!({}))
            .await
            .unwrap();
        assert!(status.to_string().contains("needs-configuration"));
        assert!(!status.to_string().contains("private-test-value"));
        assert!(!host
            .list_tools()
            .await
            .iter()
            .any(|t| t.name == "jira_ping"));
        refresh.abort();
        let _ = refresh.await;
        for handler in handlers {
            handler.abort();
            let _ = handler.await;
        }
        host.kill_all_managed_processes().await;
    }

    #[tokio::test]
    async fn disabled_kits_cannot_be_loaded_by_reload_tools_or_background_scan() {
        let root = TestKits::new();
        root.install("jira", "PORTAL_TEST_KIT_TOKEN=unused");
        let host = ToolHost::new(&PortalConfig {
            kits_enabled: false,
            kits_dir: Some(root.0.to_string_lossy().into_owned()),
            ..PortalConfig::default()
        });
        let mut changes = host.subscribe_tools_changed();
        host.refresh_kits(true).await.unwrap();
        assert!(!changes.has_changed().unwrap());
        assert!(host
            .call("portal_kits_reload", serde_json::json!({}))
            .await
            .is_err());
        assert!(!host
            .list_tools()
            .await
            .iter()
            .any(|t| t.name.starts_with("jira_")));
        // This also proves custom-tool reload uses the same broadcast path.
        host.reload_custom_tools(None).await.unwrap();
        changes.changed().await.unwrap();
    }
}

// ── HF-7: coerce string tool args to native types ──────────────────

/// Extract bool from a JSON value, accepting both native bool and string "true"/"false".
pub(crate) fn value_as_bool(v: &Value) -> Option<bool> {
    v.as_bool().or_else(|| {
        v.as_str().and_then(|s| match s {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        })
    })
}

/// Extract u64 from a JSON value, accepting both native number and string digits.
pub(crate) fn value_as_u64(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

#[cfg(test)]
mod restart_tests {
    use super::*;
    use std::time::Duration;

    fn host(supervised: bool) -> ToolHost {
        let mut host = ToolHost::new(&PortalConfig {
            kits_enabled: false,
            ..PortalConfig::default()
        });
        host.restart_supported = supervised;
        host
    }

    #[tokio::test]
    async fn unsupervised_portal_cannot_restart() {
        let host = host(false);
        assert!(!host
            .list_builtin_tools()
            .iter()
            .any(|t| t.name == "portal_restart"));
        assert!(host.handle_restart().await.is_err());
        assert!(!host.restart_requested.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn restart_waits_for_response_and_is_not_lost_before_waiter_starts() {
        let host = host(true);
        assert!(host
            .list_builtin_tools()
            .iter()
            .any(|t| t.name == "portal_restart"));
        host.handle_restart().await.unwrap();
        assert!(host.handle_restart().await.unwrap()["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("already"));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), host.wait_for_restart())
                .await
                .is_err()
        );
        host.restart_after_response();
        tokio::time::sleep(Duration::from_millis(1200)).await;
        tokio::time::timeout(Duration::from_millis(100), host.wait_for_restart())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn connection_flushes_restart_reply_before_scheduling_exit() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let host = host(true);
        let server_host = host.clone();
        // The reply exceeds this capacity: flushing must wait for our read.
        let (client, server) = tokio::io::duplex(32);
        let handler = tokio::spawn(async move {
            crate::handle_connection(server, &server_host, "test", None).await
        });
        let (reader, mut writer) = tokio::io::split(client);
        writer.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"portal_restart\",\"arguments\":{}}}\n").await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(1200), host.wait_for_restart())
                .await
                .is_err()
        );
        let mut reader = BufReader::new(reader);
        let mut reply = String::new();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut reply))
            .await
            .unwrap()
            .unwrap();
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["id"], 1);
        assert!(reply.get("error").is_none());
        tokio::time::timeout(Duration::from_secs(3), host.wait_for_restart())
            .await
            .unwrap();
        handler.abort();
        let _ = handler.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_workspace(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("portal-toolhost-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_shell_command() -> Vec<String> {
        #[cfg(windows)]
        {
            vec![std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string())]
        }
        #[cfg(not(windows))]
        {
            vec!["/bin/sh".to_string()]
        }
    }

    fn config_with_subagent(workspace: &PathBuf, command: Option<Vec<String>>) -> PortalConfig {
        let mut config = PortalConfig::default();
        config.security.workspace_root = workspace.clone();
        config.kits_enabled = false;
        config.subagent.state_dir = Some(workspace.join("state").display().to_string());
        config.subagent.command = command;
        config
    }

    fn tool_names(host: &ToolHost) -> Vec<String> {
        host.list_builtin_tools()
            .into_iter()
            .map(|t| t.name)
            .collect()
    }

    #[test]
    fn subagent_tools_are_advertised_only_when_pi_resolves() {
        let ws = temp_workspace("available");
        // A resolvable binary stands in for pi: availability is about the
        // command resolving, not about what it is.
        let host = ToolHost::new(&config_with_subagent(&ws, Some(test_shell_command())));
        let names = tool_names(&host);
        assert!(host.subagent.is_available());
        for expected in subagent::TOOL_NAMES {
            assert!(names.contains(&expected.to_string()), "missing {expected} in {names:?}");
        }
        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn subagent_tools_are_hidden_when_pi_is_missing() {
        let ws = temp_workspace("missing");
        let host = ToolHost::new(&config_with_subagent(
            &ws,
            Some(vec![ws.join("no-such-pi").display().to_string()]),
        ));
        assert!(!host.subagent.is_available());
        let names = tool_names(&host);
        assert!(
            !names.iter().any(|n| n.starts_with("portal_subagent_")),
            "a being must not be offered tools that cannot run: {names:?}"
        );
        // The rest of the built-ins are unaffected.
        assert!(names.contains(&"portal_exec".to_string()));
        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn subagent_tools_are_hidden_when_disabled() {
        let ws = temp_workspace("disabled");
        let mut config = config_with_subagent(&ws, Some(test_shell_command()));
        config.subagent.enabled = false;
        let host = ToolHost::new(&config);
        assert!(!host.subagent.is_available());
        assert!(!tool_names(&host)
            .iter()
            .any(|n| n.starts_with("portal_subagent_")));
        let _ = std::fs::remove_dir_all(ws);
    }

    #[tokio::test]
    async fn unavailable_subagent_still_answers_its_tools_with_a_reason() {
        let ws = temp_workspace("callreason");
        let host = ToolHost::new(&config_with_subagent(
            &ws,
            Some(vec![ws.join("no-such-pi").display().to_string()]),
        ));
        // Dispatch does not depend on advertisement: a stale client may still call.
        let resp = host
            .call("portal_subagent_spawn", serde_json::json!({"brief": "do it"}))
            .await
            .unwrap();
        assert_eq!(resp["isError"], true);
        let text = resp["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("subagent runtime not found"), "{text}");
        let _ = std::fs::remove_dir_all(ws);
    }

    #[tokio::test]
    async fn subagent_setup_is_dispatched_and_no_status_surface_leaks_the_key() {
        let ws = temp_workspace("setupdispatch");
        let mut config = config_with_subagent(&ws, Some(test_shell_command()));
        let path = ws.join("portal.toml");
        std::fs::write(&path, "name = \"vale\"\n").unwrap();
        config.config_path = Some(path.clone());
        config.subagent.env_passthrough = vec!["PATH".to_string()];
        let host = ToolHost::new(&config);
        assert!(host.subagent.needs_setup());

        let secret = "sk-ant-api03-host-dispatch-secret";
        let resp = host
            .call(
                "portal_subagent_setup",
                serde_json::json!({"provider": "anthropic", "model": "claude-sonnet-4-5", "api_key": secret}),
            )
            .await
            .unwrap();
        assert_eq!(resp["isError"], false, "{resp}");
        assert!(!host.subagent.needs_setup());
        assert!(PortalConfig::load(path.to_str().unwrap())
            .unwrap()
            .subagent
            .model
            .api_key
            .is_some());

        for tool in ["portal_subagent_setup", "portal_subagent_status", "portal_status"] {
            let resp = host.call(tool, serde_json::json!({})).await.unwrap();
            assert_eq!(resp["isError"], false, "{tool}: {resp}");
            assert!(!resp.to_string().contains(secret), "{tool} leaked the key: {resp}");
        }
        let _ = std::fs::remove_dir_all(ws);
    }

    #[tokio::test]
    async fn shutdown_and_cleanup_cover_the_subagent() {
        let ws = temp_workspace("shutdown");
        let host = ToolHost::new(&config_with_subagent(&ws, Some(test_shell_command())));
        // Neither path may hang or panic when nothing is running.
        host.cleanup_background_sessions().await;
        host.kill_all_managed_processes().await;
        let _ = std::fs::remove_dir_all(ws);
    }
}
