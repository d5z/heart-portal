//! Client commands are data requests, never shell commands.
use crate::config::PermissionMode;
use anyhow::{Context, Result};
use base64::Engine as _;
use serde_json::Value;
use std::{borrow::Cow, future::Future, path::PathBuf, pin::Pin};

pub const HOME_WEB_COMMAND: &str = "home-web";
const MAX_COMPUTER_SCREENSHOT_BASE64: usize = 1_200_000;

// Reserve only the desktop protocol verbs. Other @ prefixes are shell syntax
// (cmd's @echo, PowerShell arrays/hashtables), including in client-managed runs.
pub fn parse_command(command: &str) -> Option<(&str, Cow<'_, str>)> {
    let command = command.trim();
    if let Some(command) = command.strip_prefix("heart-portal ") {
        let command = command.trim_start();
        let (capability, args) = command
            .split_once(char::is_whitespace)
            .unwrap_or((command, ""));
        if matches!(capability, "work" | "scene") {
            return Some((
                capability,
                if args.is_empty() {
                    Cow::Borrowed("cli")
                } else {
                    Cow::Owned(format!("cli {}", args.trim_start()))
                },
            ));
        }
    }
    let command = command.strip_prefix('@')?;
    let (verb, args) = command
        .split_once(char::is_whitespace)
        .unwrap_or((command, ""));
    matches!(
        verb,
        "context" | "scenes" | "work" | "plugins" | "security-approve" | "security-mode"
    )
    .then_some((verb, Cow::Borrowed(args.trim())))
}

/// Normalize user-facing command spellings into the public capability protocol.
/// Internal host verbs never come from the capability name.
fn command_call(command: &str) -> Result<Option<serde_json::Value>> {
    let Some((name, args)) = parse_command(command) else {
        return Ok(None);
    };
    Ok(Some(match name {
        "security-approve" | "security-mode" => anyhow::bail!("Reserved client command"),
        "context" if !args.is_empty() => {
            serde_json::json!({"capability":"context","operation":"context.read","input":{"scene_id":args}})
        }
        "context" => serde_json::json!({"capability":"context","operation":"context.read"}),
        "scenes" => {
            anyhow::ensure!(args.is_empty(), "Usage: @scenes");
            serde_json::json!({"capability":"context","operation":"context.scenes"})
        }
        _ => serde_json::json!({"capability":name,"command":args}),
    }))
}

fn parse_capability(
    arguments: serde_json::Value,
    fixed_capability: Option<&str>,
) -> Result<serde_json::Value> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Call {
        capability: Option<String>,
        operation: Option<String>,
        id: Option<String>,
        input: Option<serde_json::Value>,
        input_json: Option<String>,
    }
    let work = fixed_capability == Some("work");
    // Some act sessions expose only portal_client. Infer only the reserved
    // computer group, never override an explicit capability or a dedicated tool.
    let inferred = fixed_capability.is_none()
        && arguments.get("capability").is_none()
        && arguments["operation"]
            .as_str()
            .is_some_and(|op| op == "computer" || op.starts_with("computer."));
    let computer = fixed_capability == Some("computer")
        || (fixed_capability.is_none() && arguments["capability"] == "computer")
        || inferred;
    anyhow::ensure!(
        work || computer || arguments["capability"] != "work",
        "Use portal_work for Work. Omit capability and keep operation and arguments."
    );
    let invalid = |field: &str, message: &str, operation: Option<&str>| {
        if !work && !computer {
            return anyhow::anyhow!("{}", message);
        }
        let help = if computer {
            serde_json::json!({"operation":"computer"})
        } else {
            operation
                .filter(|op| op.contains('.') && !op.ends_with(".help"))
                .map(|op| serde_json::json!({"operation":format!("{op}.help")}))
                .unwrap_or_else(|| serde_json::json!({}))
        };
        let allowed: &[&str] = if computer {
            &["operation", "input", "input_json"]
        } else {
            &["operation", "id", "input", "input_json"]
        };
        anyhow::anyhow!(
            "{}",
            serde_json::json!({
                "error":"invalid_parameter", "field":field, "message":message,
                "allowed":allowed, "suggested_call":help
            })
        )
    };
    let mut call: Call = serde_json::from_value(arguments).map_err(|err| {
        if computer {
            // The shared Call type also lists capability and id, which this tool rejects.
            invalid(
                "arguments",
                "Use operation=computer for the catalog or operation=computer.observe.help for fields. Pass arguments in input or input_json.",
                None,
            )
        } else {
            invalid("arguments", &err.to_string(), None)
        }
    })?;
    if computer && call.id.is_some() {
        return Err(invalid(
            "id",
            "Use input for computer operations",
            call.operation.as_deref(),
        ));
    }
    if fixed_capability.is_some() && call.capability.is_some() {
        return Err(invalid(
            "capability",
            "Dedicated tools do not take capability",
            None,
        ));
    }
    let capability = fixed_capability
        .or(call.capability.as_deref())
        .or(inferred.then_some("computer"))
        .context("Missing Desktop capability. List capabilities with portal_client {}.")?;
    anyhow::ensure!(
        capability.len() <= 64
            && capability
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_lowercase)
            && capability
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-')),
        "Unknown Desktop capability"
    );
    let help_operation = call
        .operation
        .as_deref()
        .and_then(|operation| operation.strip_suffix(".help"));
    if let Some(operation) = help_operation.or(call.operation.as_deref()) {
        let (group, action) = operation.split_once('.').unwrap_or((operation, "--help"));
        if group.is_empty()
            || !group.bytes().all(|byte| byte.is_ascii_lowercase())
            || action.is_empty()
            || !action
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
        {
            return Err(invalid(
                "operation",
                "Use a capability group or group.action",
                None,
            ));
        }
    }
    if work {
        // Explicit Work help is read-only. Forward the operation unchanged, without action data.
        if help_operation.is_some() {
            return Ok(serde_json::json!({"capability":capability,"operation":call.operation}));
        }
        // Flat callers can fill unused optional strings with empty placeholders.
        call.id = call.id.filter(|id| !id.is_empty());
        call.input_json = call.input_json.filter(|json| !json.is_empty());
    }
    let operation = call.operation.as_deref();
    let decode = |field: &str, json: &str| {
        serde_json::from_str(json)
            .map_err(|_| invalid(field, "Expected one JSON object", operation))
    };
    let input = match (call.input, call.input_json) {
        (Some(serde_json::Value::Object(input)), None) => Some(input),
        // Being act batches stringify dedicated tool input. Decode once as an object.
        (Some(serde_json::Value::String(json)), None) if work || computer => {
            Some(decode("input", &json)?)
        }
        (Some(_), None) => return Err(invalid("input", "input must be a JSON object", operation)),
        (None, Some(json)) => Some(decode("input_json", &json)?),
        (None, None) => None,
        _ => {
            return Err(invalid(
                "input_json",
                "Pass input_json or input, not both",
                operation,
            ))
        }
    };
    // Catalogs and other tools still reject nonempty help arguments.
    let catalog = call.operation.as_deref().is_none_or(|op| !op.contains('.'));
    if help_operation.is_some() || catalog {
        if call.id.is_some()
            || input
                .as_ref()
                .is_some_and(|args| !(work || computer) || !args.is_empty())
        {
            return Err(invalid(
                if call.id.is_some() { "id" } else { "input" },
                "Pass only operation for help. To supply arguments, use group.action without .help",
                operation,
            ));
        }
        return Ok(serde_json::json!({"capability":capability,"operation":call.operation}));
    }
    if call.id.as_ref().is_some_and(|id| {
        input.is_some()
            || id.is_empty()
            || id.chars().any(char::is_whitespace)
            || id.starts_with("--")
    }) {
        return Err(invalid(
            "id",
            "Pass one resource ID or one input object",
            operation,
        ));
    }
    Ok(
        serde_json::json!({"capability":capability,"operation":call.operation,"id":call.id,"input":input}),
    )
}

impl super::ToolHost {
    /// Only model-visible operations go through the registry. A recognized call
    /// must finish here, including failures, before any native shell dispatch.
    pub(super) async fn call_client_capability(
        &self,
        tool_name: &str,
        arguments: &Value,
        scene_id: Option<&str>,
        mode: PermissionMode,
    ) -> Result<Option<Value>> {
        let help =
            tool_name == "portal_client" && arguments == &serde_json::json!({"operation":"/help"});
        let capability = match tool_name {
            "portal_client"
                if help || arguments.as_object().is_some_and(|args| args.is_empty()) =>
            {
                Some(serde_json::json!({}))
            }
            "portal_client" | "portal_work" | "portal_computer" => Some(parse_capability(
                arguments.clone(),
                match tool_name {
                    "portal_work" => Some("work"),
                    "portal_computer" => Some("computer"),
                    _ => None,
                },
            )?),
            "portal_exec" => command_call(arguments["command"].as_str().unwrap_or_default())?,
            _ => None,
        };
        let Some(mut call) = capability else {
            return Ok(None);
        };
        anyhow::ensure!(
            self.client_handler.is_desktop(),
            "Desktop client unavailable: no client handler registered"
        );
        anyhow::ensure!(
            self.approval_task.is_none() || tool_name == "portal_computer",
            "Desktop commands are unavailable to subagents"
        );
        anyhow::ensure!(
            arguments
                .get("sandbox_permissions")
                .is_none_or(|v| v == "use_default"),
            "Client commands do not support shell escalation"
        );
        let discovery = tool_name != "portal_exec"
            && call["operation"]
                .as_str()
                .is_none_or(|op| !op.contains('.') || op.ends_with(".help"));
        anyhow::ensure!(
            discovery || mode != PermissionMode::ReadOnly,
            "Tool denied by permission mode"
        );
        // Both spellings must keep the same scene, registration and permission
        // checks, error examples and MCP image handling. Task access above is
        // still limited to the dedicated tool.
        let computer = call["capability"] == "computer";
        if computer {
            anyhow::ensure!(
                self.client_handler.supports_computer(),
                "Desktop computer capability unavailable"
            );
            if !discovery || self.approval_task.is_some() {
                anyhow::ensure!(
                    scene_id.is_some_and(|id| !id.trim().is_empty()),
                    "Computer operations require a source scene"
                );
            }
        }
        if !discovery {
            self.confirm_request(tool_name, arguments, scene_id).await?;
        }
        call["allowExec"] = (*self.commands.borrow()).into();
        call["supervised"] = (mode == PermissionMode::Supervised).into();
        let args = call.to_string();
        let response = if let Some(task_id) = self.approval_task.as_deref() {
            self.client_handler
                .handle_task_computer(&args, scene_id, task_id)
                .await
        } else if let (Some(chat), Some(store), true) = (&self.chat, self.client_handler.permissions(), !discovery && call["capability"] == "work") {
            // Repeated Work calls share denials only within this submission.
            let reviewed = store.chats.review(chat, (&call["operation"], &call["command"], &call["id"], &call["input"]), async {
                match self.client_handler.handle_chat_work(&args, scene_id, chat).await {
                    Err(error) if serde_json::from_str::<Value>(&error.to_string())
                        .is_ok_and(|reason| reason["error"] == "approval_denied") => Ok("deny".into()),
                    result => result,
                }
            }).await?;
            anyhow::ensure!(reviewed != "deny", "Work operation denied by user. Do not repeat this request.");
            Ok(reviewed)
        } else {
            self.client_handler
                .handle_client_command("capability", &args, scene_id)
                .await
        };
        let mut text = response.map_err(|error| {
            if computer {
                if let Ok(mut value) = serde_json::from_str::<Value>(&error.to_string()) {
                    remove_example_capability(&mut value);
                    return anyhow::anyhow!("{}", value);
                }
            }
            error
        })?;
        if help {
            let mut catalog: Value = serde_json::from_str(&text)?;
            let services = serde_json::json!({
                    "files": "Use the listed portal_file_* tools for local files within the permitted workspace.",
                    "web": "If listed, portal_web_fetch reads public URLs without local credentials.",
                    "subagent": format!("If listed, portal_subagent_spawn accepts self-contained tasks with the originating scene_id. {}", super::subagent::TASK_SCOPE),
                    "connector": "Search Being Home with kit_search_tools using the exact export without the app prefix and effect=write for changes. If no tool is callable, check diagnostics.enablement or kit_list_installed. Pass installation_id, component_id, connection_id and export to Home's kit_prepare_tool_enablement. On confirmation_required wait for user confirmation, then rediscover tools. Do not request enablement again for the same installation, account and tool while confirmation is pending. Verify uncertain writes before retrying."
            });
            catalog["portal_services"] = services;
            catalog["built_in_tools"] = self
                .list_builtin_tools()
                .into_iter()
                .map(|tool| Value::String(tool.name))
                .collect();
            catalog["scope"] =
                "Service access, local permissions and user approval still apply.".into();
            text = catalog.to_string();
        }
        if computer {
            return Ok(Some(computer_response(&text)?));
        }
        Ok(Some(
            serde_json::json!({"content":[{"type":"text","text":text}]}),
        ))
    }
}

fn remove_example_capability(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                if matches!(key.as_str(), "toolExample" | "suggested_call") {
                    if let Some(example) = value.as_object_mut() {
                        if example.remove("capability").is_some() && example.is_empty() {
                            example.insert("operation".into(), "computer".into());
                        }
                    }
                }
                remove_example_capability(value);
            }
        }
        Value::Array(values) => values.iter_mut().for_each(remove_example_capability),
        _ => {}
    }
}

// Computer screenshots are the only Desktop results promoted to MCP image blocks.
fn computer_response(text: &str) -> Result<Value> {
    let mut value: Value = serde_json::from_str(text).context("Invalid computer response")?;
    remove_example_capability(&mut value);
    let screenshot = value
        .as_object_mut()
        .and_then(|object| object.remove("screenshot"));
    let mut content = vec![serde_json::json!({"type":"text","text":value.to_string()})];
    if let Some(screenshot) = screenshot {
        let mime = screenshot["mimeType"]
            .as_str()
            .context("Invalid screenshot MIME type")?;
        let (start, end): (&[u8], &[u8]) = match mime {
            "image/jpeg" => (b"\xff\xd8\xff", b"\xff\xd9"),
            "image/png" => (
                b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR",
                b"\0\0\0\0IEND\xae\x42\x60\x82",
            ),
            _ => anyhow::bail!("Invalid screenshot MIME type"),
        };
        let data = screenshot["data"]
            .as_str()
            .context("Invalid screenshot data")?;
        anyhow::ensure!(
            data.len() <= MAX_COMPUTER_SCREENSHOT_BASE64,
            "Screenshot too large"
        );
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(data)
            .context("Invalid screenshot data")?;
        anyhow::ensure!(
            decoded.starts_with(start) && decoded.ends_with(end),
            "Invalid {mime} screenshot"
        );
        content.push(serde_json::json!({"type":"image","mimeType":mime,"data":data}));
    }
    Ok(serde_json::json!({"content":content}))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExecutionPolicy {
    pub full_access: bool,
    pub allow_exec: bool,
    #[serde(default)]
    pub resource_access: bool,
}

pub trait ClientHandler: Send + Sync {
    fn permissions(&self) -> Option<&crate::permissions::Store> { None }
    fn is_desktop(&self) -> bool {
        false
    }

    fn supports_computer(&self) -> bool {
        false
    }

    fn supervise_subagent(&self) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async { false })
    }

    fn execution_policy<'a>(
        &'a self, _task: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Option<ExecutionPolicy>> + Send + 'a>> {
        Box::pin(async { None })
    }
    fn handle_chat_work<'a>(
        &'a self, args: &'a str, scene_id: Option<&'a str>, source: &'a crate::permissions::chat::Binding,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
        let _ = source;
        self.handle_client_command("capability", args, scene_id)
    }
    fn handle_task_computer<'a>(
        &'a self,
        _args: &'a str,
        _scene_id: Option<&'a str>,
        _task_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
        Box::pin(async { anyhow::bail!("Desktop task computer unavailable") })
    }
    fn handle_client_command<'a>(
        &'a self,
        verb: &'a str,
        args: &'a str,
        scene_id: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>;
}

pub struct NoClientHandler;
impl ClientHandler for NoClientHandler {
    fn handle_client_command<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
        Box::pin(async { anyhow::bail!("no client handler registered") })
    }
}

/// Desktop publishes a rotating local capability. Re-read it on every call so
/// a supervised Portal can survive Desktop restarts without retaining a token.
pub struct DesktopClientHandler {
    pub file: PathBuf,
    pub endpoint: String,
    pub(crate) permissions: Option<crate::permissions::Store>,
}
// A local executor override can only restrict the desktop grant.
fn subagent_allows_full_access(file: &std::path::Path) -> bool {
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) => return error.kind() == std::io::ErrorKind::NotFound,
    };
    let Ok(settings) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    if settings.is_array() {
        return true;
    } // Legacy disabled executor IDs.
    if !settings["disabled"].is_array() {
        return false;
    }
    let Some(permissions) = settings.get("permissions") else {
        return true;
    };
    permissions.is_object()
        && permissions
            .get("internal")
            .is_none_or(|mode| mode == "follow" || mode == "full-access")
}

impl ClientHandler for DesktopClientHandler {
    fn supports_computer(&self) -> bool {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::fs::File::open(&self.file)
            .and_then(|file| file.take(4096).read_to_end(&mut bytes))
            .ok()
            .and_then(|_| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|registration| {
                registration["capabilityProtocol"] == 2 && registration["computerProtocol"] == 1
            })
    }
    fn is_desktop(&self) -> bool {
        true
    }
    fn supervise_subagent(&self) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        let file = self.file.with_file_name("work-agent-connections.json");
        Box::pin(async move {
            !tokio::task::spawn_blocking(move || subagent_allows_full_access(&file))
                .await
                .unwrap_or(false)
        })
    }

    fn execution_policy<'a>(
        &'a self, task: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Option<ExecutionPolicy>> + Send + 'a>> {
        Box::pin(async move {
            let reply = self.handle_client_command("security-mode", task.unwrap_or_default(), None).await.ok()?;
            serde_json::from_str(&reply).ok()
        })
    }

    fn permissions(&self) -> Option<&crate::permissions::Store> {
        self.permissions.as_ref()
    }
    fn handle_client_command<'a>(
        &'a self,
        verb: &'a str,
        args: &'a str,
        scene_id: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
        self.send_client_command(verb, args, scene_id, None, None)
    }
    fn handle_chat_work<'a>(
        &'a self, args: &'a str, scene_id: Option<&'a str>, source: &'a crate::permissions::chat::Binding,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
        self.send_client_command("capability", args, scene_id, None, Some(source))
    }
    fn handle_task_computer<'a>(
        &'a self,
        args: &'a str,
        scene_id: Option<&'a str>,
        task_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
        self.send_client_command("capability", args, scene_id, Some(task_id), None)
    }
}

impl DesktopClientHandler {
    fn send_client_command<'a>(
        &'a self,
        verb: &'a str,
        args: &'a str,
        scene_id: Option<&'a str>,
        task_id: Option<&'a str>,
        source: Option<&'a crate::permissions::chat::Binding>,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
        Box::pin(async move {
            let bytes = tokio::fs::read(&self.file)
                .await
                .context("Desktop client unavailable")?;
            anyhow::ensure!(bytes.len() < 4096, "Invalid Desktop client registration");
            let registration: serde_json::Value = serde_json::from_slice(&bytes)?;
            if verb == "task-delegated" && registration["resourceProtocol"] != 1 {
                return Ok(String::new());
            }
            if verb == "security-mode" {
                anyhow::ensure!(registration["permissionProtocol"] == 1, "Desktop execution policy unavailable");
            }
            let port = registration["port"]
                .as_u64()
                .filter(|p| *p > 0 && *p <= 65535)
                .context("Invalid client port")?;
            let token = registration["token"]
                .as_str()
                .context("Missing client token")?;
            // Approval lifetime belongs to the live invocation. Dropping it closes
            // the socket and revokes the Desktop request, including on cancellation.
            let client = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(std::time::Duration::from_secs(5));
            let client = match verb {
                "security-approve" | "capability" | "file-trash" | "device-action" | "sandbox-review" => client,
                HOME_WEB_COMMAND => client.timeout(std::time::Duration::from_secs(40)),
                _ => client.timeout(std::time::Duration::from_secs(10)),
            };
            let mut body =
                serde_json::json!({"verb":verb,"sceneId":scene_id,"endpoint":self.endpoint});
            if let Some(task_id) = task_id {
                anyhow::ensure!(
                    registration["computerProtocol"] == 1,
                    "Desktop computer capability unavailable"
                );
                anyhow::ensure!(
                    task_id.strip_prefix("sub_").is_some_and(|id| !id.is_empty()
                        && id.len() <= 160
                        && id
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))),
                    "Invalid task identity"
                );
                anyhow::ensure!(
                    scene_id.is_some_and(|id| !id.trim().is_empty()),
                    "Computer operations require a source scene"
                );
                let call: Value = serde_json::from_str(args)?;
                anyhow::ensure!(
                    verb == "capability" && call["capability"] == "computer",
                    "Invalid task capability"
                );
                body["taskId"] = task_id.into();
            }
            if verb == "capability" {
                anyhow::ensure!(
                    registration["capabilityProtocol"] == 2,
                    "Desktop capability protocol mismatch. Update Desktop and Portal together."
                );
                body["call"] = serde_json::from_str(args)?;
                if let Some(chat) = source {
                    body["submission"] = serde_json::json!({"id":chat.id,"manual":chat.manual,"summary":chat.summary});
                }
            } else {
                body["args"] = args.into();
            }
            let response = client
                .build()?
                .post(format!("http://127.0.0.1:{port}/command"))
                .bearer_auth(token)
                .json(&body)
                .send()
                .await
                .context("Desktop client unavailable")?;
            anyhow::ensure!(
                response.status().is_success(),
                "Desktop client rejected request ({})",
                response.status()
            );
            let value: serde_json::Value = response.json().await?;
            if let Some(error) = value["error"].as_str() {
                anyhow::bail!("{error}");
            }
            let text = value["text"].as_str().context("Invalid client response")?;
            // Negotiate separately: older engines reject unknown execution policy fields.
            if verb == "security-mode" && registration["resourceProtocol"] == 1 {
                let mut policy: Value = serde_json::from_str(text)?;
                anyhow::ensure!(policy.is_object(), "Invalid client policy");
                policy["resourceAccess"] = true.into();
                return Ok(policy.to_string());
            }
            Ok(text.to_owned())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::PortalConfig, tools::ToolHost};
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn work_help_ignores_prefilled_arguments() {
        let call = json!({
            "operation": "run.start.help", "id": "", "input_json": "",
            "input": {
                "cursor": "", "item_id": "", "limit": 0, "request_id": "",
                "scope": "scene", "section": "requirements", "task_id": "", "title": ""
            }
        });
        assert_eq!(
            parse_capability(call, Some("work")).unwrap(),
            json!({"capability":"work","operation":"run.start.help"})
        );
        for args in [
            json!({"operation":"task.list.help","input":r#"{"limit":2}"#}),
            json!({"operation":"task.list.help","input":{"limit":2}}),
            json!({"operation":"task.list.help","input_json":r#"{"limit":2}"#}),
            json!({"operation":"task.list.help","input":{},"input_json":"{}"}),
        ] {
            assert_eq!(
                parse_capability(args.clone(), Some("work")).unwrap(),
                json!({"capability":"work","operation":args["operation"]})
            );
        }
    }

    #[test]
    fn work_omits_empty_optional_strings_without_dropping_action_inputs() {
        let input = json!({"item_id":"work_example","request_id":"start-1"});
        let call = json!({"operation":"run.start","id":"","input":input,"input_json":""});
        let parsed = parse_capability(call, Some("work")).unwrap();
        assert!(parsed["id"].is_null());
        assert_eq!(parsed["input"], input);
        let lookup = json!({"operation":"task.get","id":"work_example","input_json":""});
        assert_eq!(
            parse_capability(lookup, Some("work")).unwrap()["id"],
            "work_example"
        );
    }

    struct Echo;
    impl ClientHandler for Echo {
        fn is_desktop(&self) -> bool {
            true
        }

        fn handle_client_command<'a>(
            &'a self,
            verb: &'a str,
            args: &'a str,
            scene: Option<&'a str>,
        ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
            Box::pin(async move {
                assert_eq!(verb, "capability");
                let mut call: serde_json::Value = serde_json::from_str(args)?;
                if call["capability"].is_null() {
                    return Ok(
                        json!({"capabilities":["bookmarks"],"services":{"bookmarks":"Save links"}})
                            .to_string(),
                    );
                }
                call["scene"] = json!(scene);
                Ok(call.to_string())
            })
        }
    }

    struct ComputerEcho;
    impl ClientHandler for ComputerEcho {
        fn is_desktop(&self) -> bool {
            true
        }
        fn supports_computer(&self) -> bool {
            true
        }
        fn handle_client_command<'a>(
            &'a self,
            _: &'a str,
            args: &'a str,
            scene: Option<&'a str>,
        ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
            Box::pin(async move {
                let call: Value = serde_json::from_str(args)?;
                assert_eq!(call["capability"], "computer");
                Ok(json!({"scene":scene,"call":call,"toolExample":{"capability":"computer","operation":"computer.observe"},"screenshot":{"mimeType":"image/jpeg","data":"/9j/2Q=="}}).to_string())
            })
        }
    }

    #[test]
    fn computer_discovery_suggests_a_valid_catalog_without_reinterpreting_arguments() {
        let parse = |args| parse_capability(args, Some("computer"));
        for args in [
            json!({"unexpected":"?"}),
            json!({"operation":"?"}),
            json!({"capability":"work"}),
            json!({"operation":"computer.launch","id":"app"}),
            json!({"operation":"computer.observe.help","input":{"app":"Safari"}}),
            json!({"operation":"computer.launch","input_json":"[]"}),
            json!({"operation":"computer.launch","input":{},"input_json":"{}"}),
        ] {
            let error: Value = serde_json::from_str(&parse(args).unwrap_err().to_string()).unwrap();
            assert_eq!(error["error"], "invalid_parameter");
            assert_eq!(
                error["allowed"],
                json!(["operation", "input", "input_json"])
            );
            assert_eq!(error["suggested_call"], json!({"operation":"computer"}));
            assert_eq!(
                parse(error["suggested_call"].clone()).unwrap(),
                json!({"capability":"computer","operation":"computer"})
            );
        }
        let action = parse(json!({
            "operation":"computer.launch","input_json":r#"{"app":"Safari"}"#
        }))
        .unwrap();
        assert_eq!(action["input"], json!({"app":"Safari"}));
        for tool in [None, Some("work")] {
            let error = parse_capability(json!({"unexpected":"?"}), tool).unwrap_err();
            assert!(error.to_string().contains("unknown field `unexpected`"));
        }
    }

    #[tokio::test]
    async fn computer_requires_advertisement_scene_and_returns_image_content() {
        let mut config = PortalConfig::default();
        let old = ToolHost::new(&config).with_client_handler(Arc::new(Echo));
        assert!(!old
            .list_builtin_tools()
            .iter()
            .any(|tool| tool.name == "portal_computer"));
        assert!(old.call("portal_computer", json!({})).await.is_err());
        let host = ToolHost::new(&config).with_client_handler(Arc::new(ComputerEcho));
        assert!(host
            .list_builtin_tools()
            .iter()
            .any(|tool| tool.name == "portal_computer"));
        assert_eq!(
            host.call("portal_client", json!({"capability":"computer"}))
                .await
                .unwrap(),
            host.call("portal_computer", json!({})).await.unwrap()
        );
        assert!(host
            .call("portal_computer", json!({"operation":"computer.observe"}))
            .await
            .is_err());
        assert!(host
            .call("portal_computer", json!({"capability":"computer"}))
            .await
            .is_err());
        let result = host
            .call_with_scene(
                "portal_computer",
                json!({"operation":"computer.observe","input_json":"{}"}),
                Some("scene-a"),
            )
            .await
            .unwrap();
        assert_eq!(
            result["content"][1],
            json!({"type":"image","mimeType":"image/jpeg","data":"/9j/2Q=="})
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains("/9j/2Q=="));
        let body: Value = serde_json::from_str(text).unwrap();
        assert_eq!(body["scene"], "scene-a");
        assert!(body["toolExample"].get("capability").is_none());
        config.security.permission_mode = PermissionMode::ReadOnly;
        let restricted = ToolHost::new(&config).with_client_handler(Arc::new(ComputerEcho));
        for arguments in [
            json!({"capability":"computer","operation":"computer.observe","input":{}}),
            json!({"operation":"computer.observe","input_json":"{}"}),
            json!({"operation":"computer.observe","input":"{}"}),
        ] {
            assert_eq!(
                host.call_with_scene("portal_client", arguments.clone(), Some("scene-a"))
                    .await
                    .unwrap(),
                result
            );
            for (caller, scene, reason) in [
                (&old, Some("scene-a"), "capability unavailable"),
                (&host, None, "source scene"),
                (&restricted, Some("scene-a"), "permission mode"),
            ] {
                let error = caller
                    .call_with_scene("portal_client", arguments.clone(), scene)
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains(reason), "{error}");
            }
        }
        for args in [
            json!({"operation":"computer"}),
            json!({"operation":"computer.observe.help"}),
            json!({"capability":"computer","operation":"computer.observe.help"}),
        ] {
            assert!(restricted.call("portal_client", args).await.is_ok());
        }
        for args in [
            json!({"operation":"computerized.observe"}),
            json!({"operation":"scene.list"}),
            json!({"operation":"computer.observe","id":"not-an-input"}),
            json!({"operation":"computer.observe","taskId":"sub_forged"}),
            json!({"capability":"computer","operation":"computer.observe","input":{},"input_json":"{}"}),
        ] {
            assert!(parse_capability(args, None).is_err());
        }
        let explicit = parse_capability(
            json!({"operation":"computer.observe","capability":"plugins"}),
            None,
        )
        .unwrap();
        assert_eq!(explicit["capability"], "plugins");
        assert!(restricted
            .call("portal_computer", json!({"operation":"computer"}))
            .await
            .is_ok());
        assert!(restricted
            .call(
                "portal_computer",
                json!({"operation":"computer.observe.help"})
            )
            .await
            .is_ok());
        assert!(restricted
            .call_with_scene(
                "portal_computer",
                json!({"operation":"computer.observe"}),
                Some("scene-a")
            )
            .await
            .is_err());
    }

    #[test]
    fn computer_response_returns_png_as_an_image_block() {
        let data = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
        let reply = computer_response(
            &json!({
                "snapshot": {"id": "fixture"},
                "screenshot": {"mimeType":"image/png","data":data}
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            reply["content"][0]["text"],
            r#"{"snapshot":{"id":"fixture"}}"#
        );
        assert_eq!(
            reply["content"][1],
            json!({"type":"image","mimeType":"image/png","data":data})
        );

        let mut png = base64::engine::general_purpose::STANDARD
            .decode(data)
            .unwrap();
        png.pop();
        let truncated = base64::engine::general_purpose::STANDARD.encode(png);
        let error = computer_response(
            &json!({"screenshot":{"mimeType":"image/png","data":truncated}}).to_string(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("Invalid image/png screenshot"));
    }

    #[test]
    fn computer_decodes_batch_arguments_once() {
        let call = parse_capability(
            json!({"operation":"computer.observe","input":r#"{"app":"Editor"}"#}),
            Some("computer"),
        )
        .unwrap();
        assert_eq!(call["input"]["app"], "Editor");
        assert!(parse_capability(
            json!({"operation":"computer.observe","input":"[]"}),
            Some("computer")
        )
        .is_err());
    }

    #[test]
    fn computer_screenshot_rejects_invalid_or_oversized_data() {
        let mut jpeg = vec![0xff, 0xd8, 0xff];
        jpeg.resize(899_998, 0);
        jpeg.extend_from_slice(&[0xff, 0xd9]);
        let data = base64::engine::general_purpose::STANDARD.encode(&jpeg);
        assert_eq!(data.len(), 1_200_000);
        let reply = computer_response(
            &json!({"screenshot":{"mimeType":"image/jpeg","data":data}}).to_string(),
        )
        .unwrap();
        assert_eq!(reply["content"][0]["text"], "{}");
        assert_eq!(reply["content"][1]["data"], data);

        jpeg.insert(3, 0);
        let over_limit = base64::engine::general_purpose::STANDARD.encode(&jpeg);
        assert_eq!(over_limit.len(), 1_200_004);
        for screenshot in [
            json!({"mimeType":"image/png","data":"/9j/2Q=="}),
            json!({"mimeType":"image/jpeg","data":"not-base64"}),
            json!({"mimeType":"image/jpeg","data":"YQ=="}),
            json!({"mimeType":"image/jpeg","data":over_limit}),
            json!({"mimeType":"image/webp","data":"/9j/2Q=="}),
        ] {
            assert!(computer_response(&json!({"screenshot":screenshot}).to_string()).is_err());
        }
        let error = computer_response(
            &json!({"screenshot":{"mimeType":"image/png","data":over_limit}}).to_string(),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "Screenshot too large");
    }

    #[test]
    fn computer_discovery_checks_registration_version() {
        let file =
            std::env::temp_dir().join(format!("portal-computer-{}.json", uuid::Uuid::new_v4()));
        let handler = DesktopClientHandler {
            file: file.clone(),
            endpoint: "test".into(),
            permissions: None,
        };
        for (registration, expected) in [
            (json!({"capabilityProtocol":2}), false),
            (json!({"capabilityProtocol":1,"computerProtocol":1}), false),
            (json!({"capabilityProtocol":2,"computerProtocol":1}), true),
        ] {
            std::fs::write(&file, registration.to_string()).unwrap();
            assert_eq!(handler.supports_computer(), expected);
        }
        std::fs::remove_file(file).unwrap();
    }

    #[tokio::test]
    async fn shell_at_prefixes_work_with_and_without_a_desktop_handler() {
        for command in [
            "@echo marker",
            "@(1,2) | Write-Output",
            "@{key=1}",
            "@unknown",
        ] {
            assert!(parse_command(command).is_none());
        }
        let mut config = PortalConfig::default();
        config.security.workspace_root = std::env::temp_dir();
        // Desktop uses the packaged sandbox executable, not the test harness.
        let mut desktop = config.clone();
        desktop.security.permission_mode = PermissionMode::Supervised;
        let plan = super::super::security::plan(&desktop, "portal_exec", &json!({"command":"@echo marker"}), true).unwrap();
        assert_ne!(plan.isolation, "host-tool");
        {
            let host = ToolHost::new(&config);
            let command = if cfg!(windows) {
                "@echo shell-marker"
            } else {
                "@not-a-command 2>/dev/null || printf shell-marker"
            };
            let result = host
                .call("portal_exec", json!({"command":command}))
                .await
                .unwrap();
            assert_eq!(result["isError"], false);
            assert!(result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("shell-marker"));
            #[cfg(windows)]
            {
                let result = host
                    .call(
                        "portal_exec",
                        json!({"command":"@(1,2) | Write-Output", "shell":"powershell"}),
                    )
                    .await
                    .unwrap();
                assert_eq!(result["isError"], false);
                assert!(result["content"][0]["text"].as_str().unwrap().contains("1"));
            }
        }
    }

    #[tokio::test]
    async fn service_help_combines_the_live_catalog_and_enabled_tools_without_shell_access() {
        let mut config = PortalConfig::default();
        config.security.permission_mode = PermissionMode::ReadOnly;
        config.tools.file = false;
        let help = json!({"operation":"/help"});
        assert!(ToolHost::new(&config)
            .call("portal_client", help.clone())
            .await
            .is_err());
        let host = ToolHost::new(&config).with_client_handler(Arc::new(Echo));
        let reply = host.call("portal_client", help.clone()).await.unwrap();
        let catalog: serde_json::Value =
            serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
        let tools = catalog["built_in_tools"].as_array().unwrap();
        assert!(tools.contains(&json!("portal_client")));
        assert!(!tools.contains(&json!("portal_file_read")));
        assert!(host
            .call("portal_client", json!({"operation":"/help","input":{}}))
            .await
            .is_err());
        assert!(host.call("portal_work", help.clone()).await.is_err());
        config.tools.exec = false;
        let disabled = ToolHost::new(&config).with_client_handler(Arc::new(Echo));
        assert!(disabled.call("portal_client", help).await.is_ok());
        assert_eq!(catalog["services"]["bookmarks"], "Save links");
        assert_eq!(catalog["capabilities"], json!(["bookmarks"]));
    }

    #[tokio::test]
    async fn dispatches_client_commands_and_preserves_metadata() {
        let config = PortalConfig::default();
        let host = ToolHost::new(&config).with_client_handler(Arc::new(Echo));
        for (command, name, expected) in [
            ("@context scene-b", "context", "context.read"),
            ("  @context\t scene-b  ", "context", "context.read"),
            ("@scenes", "context", "context.scenes"),
            ("@work sub_one", "work", "sub_one"),
            ("heart-portal work --help", "work", "cli --help"),
            ("heart-portal work task list", "work", "cli task list"),
            ("heart-portal work", "work", "cli"),
            ("@context", "context", "context.read"),
            ("@plugins ; echo forbidden", "plugins", "; echo forbidden"),
        ] {
            let request = serde_json::from_value(json!({"jsonrpc":"2.0", "id":1, "method":"tools/call",
                "params":{"name":"portal_exec", "arguments":{"command":command,"background":true}, "_meta":{"scene_id":"scene-a"}}})).unwrap();
            let response = crate::handle_request(&request, &host, "test").await;
            let call: serde_json::Value = serde_json::from_str(
                response.result.unwrap()["content"][0]["text"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(call["scene"], "scene-a");
            assert_eq!(call["capability"], name);
            assert_eq!(call.get("operation").unwrap_or(&call["command"]), expected);
            if command.contains("scene-b") {
                assert_eq!(call["input"]["scene_id"], "scene-b");
            }
        }

        for args in [
            json!({"capability":"work"}),
            json!({"capability":"work","operation":"task.list"}),
            json!({"capability":"work","operation":"task.create","input":{"title":"待处理"}}),
        ] {
            let err = host.call("portal_client", args).await.unwrap_err();
            assert!(err.to_string().contains("Use portal_work"));
        }
        for args in [
            json!({"capability":"bookmarks","operation":"links.create","input":{"title":"待处理"}}),
            json!({"capability":"scene","operation":"scene.update","input":{"scene_id":"desktop-a","name":"项目讨论"}}),
        ] {
            let result = host
                .call_with_scene("portal_client", args.clone(), Some("scene-a"))
                .await
                .unwrap();
            let call: serde_json::Value =
                serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(call["scene"], "scene-a");
            assert_eq!(call["input"], args["input"]);
            assert_eq!(call["operation"], args["operation"]);
            assert_eq!(call["capability"], args["capability"]);
            assert!(call.get("command").is_none());
        }
        for args in [
            json!({}),
            json!({"input":{}}),
            json!({"operation":"task"}),
            json!({"operation":"task","input":{}}),
            json!({"operation":"task.get.help"}),
            json!({"operation":"task.list.help","input":{}}),
            json!({"operation":"task.list.help","input_json":"{}"}),
            json!({"operation":"task.get","id":"work_example"}),
            json!({"operation":"run.start","input":r#"{"item_id":"work_example","executor":"codex","request_id":"start-1"}"#}),
            json!({"operation":"run.models","input":{"executor":"internal"}}),
        ] {
            let response = host
                .call_with_scene("portal_work", args.clone(), Some("scene-a"))
                .await
                .unwrap();
            let call: serde_json::Value =
                serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(call["capability"], "work");
            assert_eq!(call["operation"], args["operation"]);
            assert_eq!(call["id"], args["id"]);
            if args["operation"] == "run.start" {
                assert_eq!(call["input"]["request_id"], "start-1");
            }
        }
        assert!(host
            .call("portal_work", json!({"capability":"plugins"}))
            .await
            .is_err());
        let delete_help = host
            .call(
                "portal_work",
                json!({"operation":"task.delete.help","id":"work_example"}),
            )
            .await
            .unwrap();
        let call: Value =
            serde_json::from_str(delete_help["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(call["operation"], "task.delete.help");
        assert!(call.get("id").is_none() && call.get("input").is_none());
        assert!(host
            .call(
                "portal_client",
                json!({"capability":"scene","operation":"scene.create","input":r#"{"name":"A"}"#})
            )
            .await
            .is_err());
        for input in [
            json!([]),
            json!(1),
            json!("[]"),
            json!("null"),
            json!(r#""{}""#),
            json!("{} trailing"),
        ] {
            assert!(host
                .call(
                    "portal_work",
                    json!({"operation":"task.list","input":input})
                )
                .await
                .is_err());
        }
        for args in [
            json!({"operation":"task.list","input":"{}","input_json":"{}"}),
            json!({"operation":"run.start.help","capability":"work"}),
            json!({"operation":"run.start.extra.help","input":{"item_id":"work_example"}}),
            json!({"operation":"task","input":{"limit":2}}),
            json!({"input":{"title":"not an action"}}),
        ] {
            assert!(host.call("portal_work", args).await.is_err());
        }
        let err = host
            .call(
                "portal_work",
                json!({"operation":"task.get","id":"work_example","input":{"section":"children"}}),
            )
            .await
            .unwrap_err();
        let info: serde_json::Value = serde_json::from_str(&err.to_string()).unwrap();
        assert_eq!(info["error"], "invalid_parameter");
        assert_eq!(info["field"], "id");
        assert_eq!(info["suggested_call"], json!({"operation":"task.get.help"}));
        for (args, field) in [
            (json!({"operation":"task.create","id":"--input={}"}), "id"),
            (
                json!({"operation":"task.create","input_json":"[]"}),
                "input_json",
            ),
            (
                json!({"operation":"task.create","input":"not JSON"}),
                "input",
            ),
        ] {
            let err = host.call("portal_work", args).await.unwrap_err();
            let info: serde_json::Value = serde_json::from_str(&err.to_string()).unwrap();
            assert_eq!(info["field"], field);
            assert_eq!(
                info["suggested_call"],
                json!({"operation":"task.create.help"})
            );
        }
        assert!(host
            .call(
                "portal_client",
                json!({"capability":"../plugins","operation":"task.list"})
            )
            .await
            .is_err());
        assert!(host
            .call(
                "portal_client",
                json!({"capability":"bookmarks","operation":"links.list && echo invalid"})
            )
            .await
            .is_err());

        let mut restricted = PortalConfig::default();
        restricted.security.permission_mode = PermissionMode::ReadOnly;
        let host = ToolHost::new(&restricted).with_client_handler(Arc::new(Echo));
        assert!(host
            .call(
                "portal_client",
                json!({"capability":"bookmarks","operation":"links.create","input":{"title":"Denied"}})
            )
            .await
            .is_err());
        assert!(host
            .call(
                "portal_work",
                json!({"operation":"task.create","input":{"title":"Denied"}})
            )
            .await
            .is_err());
    }

    #[tokio::test]
    async fn unregistered_and_disabled_commands_never_fall_through_to_shell() {
        let mut config = PortalConfig::default();
        let host = ToolHost::new(&config);
        assert!(host
            .call("portal_exec", json!({"command":"@context"}))
            .await
            .unwrap_err()
            .to_string()
            .contains("no client handler"));
        config.tools.exec = false;
        let host = ToolHost::new(&config).with_client_handler(Arc::new(Echo));
        assert!(host
            .call("portal_exec", json!({"command":"@scenes"}))
            .await
            .unwrap_err()
            .to_string()
            .contains("disabled"));
    }
    #[tokio::test]
    async fn parallel_approvals_reach_desktop_and_do_not_block_reads() {
        use axum::{routing::post, Json, Router};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (arrived, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let gate = release.clone();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/command",
                    post(move |Json(body): Json<serde_json::Value>| {
                        let arrived = arrived.clone();
                        let gate = gate.clone();
                        async move {
                            let verb = body["verb"].as_str().unwrap().to_owned();
                            arrived.send(verb.clone()).unwrap();
                            if verb == "security-approve" {
                                gate.acquire().await.unwrap().forget();
                            }
                            Json(json!({"text":"allow-once"}))
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        });
        let file =
            std::env::temp_dir().join(format!("portal-approval-{}.json", uuid::Uuid::new_v4()));
        tokio::fs::write(
            &file,
            json!({"port":port,"token":"fixture","capabilityProtocol":2}).to_string(),
        )
        .await
        .unwrap();
        let handler = Arc::new(DesktopClientHandler {
            file: file.clone(),
            endpoint: "https://fixture.test/a".into(),
            permissions: None,
        });
        let first_handler = handler.clone();
        let first = tokio::spawn(async move {
            first_handler
                .handle_client_command("security-approve", "{}", None)
                .await
        });
        assert_eq!(requests.recv().await.unwrap(), "security-approve");
        let second_handler = handler.clone();
        let second = tokio::spawn(async move {
            second_handler
                .handle_client_command("security-approve", "{}", None)
                .await
        });
        assert_eq!(requests.recv().await.unwrap(), "security-approve");
        handler
            .handle_client_command(
                "capability",
                r#"{"capability":"context","operation":"context.read"}"#,
                None,
            )
            .await
            .unwrap();
        assert_eq!(requests.recv().await.unwrap(), "capability");
        release.add_permits(2);
        assert_eq!(first.await.unwrap().unwrap(), "allow-once");
        assert_eq!(second.await.unwrap().unwrap(), "allow-once");
        tokio::fs::remove_file(file).await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn desktop_task_computer_sends_trusted_identity_outside_model_call() {
        use axum::{routing::post, Json, Router};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/command",
                    post(move |Json(body): Json<Value>| {
                        let send = send.clone();
                        async move {
                            send.send(body).unwrap();
                            Json(json!({"text":"{}"}))
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        });
        let file =
            std::env::temp_dir().join(format!("portal-task-client-{}.json", uuid::Uuid::new_v4()));
        tokio::fs::write(
            &file,
            json!({"port":port,"token":"fixture","capabilityProtocol":2,"computerProtocol":1})
                .to_string(),
        )
        .await
        .unwrap();
        let handler = DesktopClientHandler {
            file: file.clone(),
            endpoint: "https://fixture.test/a".into(),
            permissions: None,
        };
        let args = r#"{"capability":"computer","operation":"computer.observe","input":{"app":"TextEdit"}}"#;
        handler
            .handle_task_computer(args, Some("scene-a"), "sub_abc")
            .await
            .unwrap();
        let body = receive.recv().await.unwrap();
        assert_eq!(body["taskId"], "sub_abc");
        assert_eq!(body["sceneId"], "scene-a");
        assert!(body["call"].get("taskId").is_none());
        assert_eq!(body["call"]["input"]["app"], "TextEdit");
        assert!(handler
            .handle_task_computer(args, Some("scene-a"), "bad")
            .await
            .is_err());
        assert!(handler
            .handle_task_computer(args, None, "sub_abc")
            .await
            .is_err());
        assert!(handler
            .handle_task_computer(r#"{"capability":"work"}"#, Some("scene-a"), "sub_abc")
            .await
            .is_err());
        tokio::fs::remove_file(file).await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn desktop_transport_authenticates_and_reloads_registration() {
        use axum::{http::HeaderMap, routing::post, Json, Router};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/command", post(|headers: HeaderMap, Json(body): Json<serde_json::Value>| async move {
                assert_eq!(headers["authorization"], "Bearer fixture-capability");
                assert_eq!(body, json!({"verb":"capability", "call":{"capability":"context","operation":"context.read","id":"scene-b"}, "sceneId":"scene-a", "endpoint":"https://fixture.test/a"}));
                Json(json!({"text":"跨场景历史"}))
            }))).await.unwrap();
        });
        let file =
            std::env::temp_dir().join(format!("portal-client-{}.json", uuid::Uuid::new_v4()));
        tokio::fs::write(
            &file,
            json!({"port":port,"token":"fixture-capability","capabilityProtocol":2}).to_string(),
        )
        .await
        .unwrap();
        let handler = DesktopClientHandler {
            permissions: None,
            file: file.clone(),
            endpoint: "https://fixture.test/a".into(),
        };
        assert_eq!(
            handler
                .handle_client_command(
                    "capability",
                    r#"{"capability":"context","operation":"context.read","id":"scene-b"}"#,
                    Some("scene-a")
                )
                .await
                .unwrap(),
            "跨场景历史"
        );
        tokio::fs::write(
            &file,
            json!({"port":port,"token":"fixture-capability","capabilityProtocol":1}).to_string(),
        )
        .await
        .unwrap();
        assert!(handler
            .handle_client_command("capability", "{}", None)
            .await
            .unwrap_err()
            .to_string()
            .contains("protocol mismatch"));
        tokio::fs::remove_file(file).await.unwrap();
        assert!(handler
            .handle_client_command(
                "capability",
                r#"{"capability":"context","operation":"context.read","id":"scene-b"}"#,
                None
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("unavailable"));
        server.abort();
    }
}
