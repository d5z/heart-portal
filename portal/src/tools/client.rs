//! Client commands are data requests, never shell commands.
use crate::config::PermissionMode;
use anyhow::{Context, Result};
use base64::Engine as _;
use serde_json::Value;
use std::{borrow::Cow, future::Future, path::PathBuf, pin::Pin};

pub const HOME_WEB_COMMAND: &str = "home-web";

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
        "context" | "scenes" | "work" | "plugins" | "security-approve"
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
        "security-approve" => anyhow::bail!("Reserved client command"),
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
    anyhow::ensure!(
        work || arguments["capability"] != "work",
        "Use portal_work for Work. Omit capability and keep operation and arguments."
    );
    let invalid = |field: &str, message: &str, operation: Option<&str>| {
        if !work {
            return anyhow::anyhow!("{}", message);
        }
        let help = operation
            .filter(|op| op.contains('.') && !op.ends_with(".help"))
            .map(|op| serde_json::json!({"operation":format!("{op}.help")}))
            .unwrap_or_else(|| serde_json::json!({}));
        anyhow::anyhow!(
            "{}",
            serde_json::json!({
                "error":"invalid_parameter", "field":field, "message":message,
                "allowed":["operation","id","input","input_json"], "suggested_call":help
            })
        )
    };
    let call: Call = serde_json::from_value(arguments)
        .map_err(|err| invalid("arguments", &err.to_string(), None))?;
    if fixed_capability.is_some() && call.capability.is_some() {
        return Err(invalid(
            "capability",
            "portal_work does not take capability",
            None,
        ));
    }
    let capability = fixed_capability
        .or(call.capability.as_deref())
        .context("Missing Desktop capability")?;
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
    let operation = call.operation.as_deref();
    let decode = |field: &str, json: &str| {
        serde_json::from_str(json)
            .map_err(|_| invalid(field, "Expected one JSON object", operation))
    };
    let input = match (call.input, call.input_json) {
        (Some(serde_json::Value::Object(input)), None) => Some(input),
        // Being act batches stringify Work input. Decode once as an object.
        (Some(serde_json::Value::String(json)), None) if work => {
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
    // Empty Work inputs are harmless on help requests. Never discard actual arguments.
    let catalog = call.operation.as_deref().is_none_or(|op| !op.contains('.'));
    if help_operation.is_some() || catalog {
        if call.id.is_some() || input.as_ref().is_some_and(|args| !work || !args.is_empty()) {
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
            "portal_client" | "portal_work" => Some(parse_capability(
                arguments.clone(),
                (tool_name == "portal_work").then_some("work"),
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
            self.approval_task.is_none(),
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
        call["allowExec"] = self.config.tools.exec.into();
        call["supervised"] = (mode == PermissionMode::Supervised).into();
        let mut text = self
            .client_handler
            .handle_client_command("capability", &call.to_string(), scene_id)
            .await?;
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
        Ok(Some(
            serde_json::json!({"content":[{"type":"text","text":text}]}),
        ))
    }
}

pub trait ClientHandler: Send + Sync {
    fn is_desktop(&self) -> bool {
        false
    }

    fn supervise_subagent(&self) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async { false })
    }

    fn live_permission_mode(
        &self,
    ) -> Pin<Box<dyn Future<Output = Option<PermissionMode>> + Send + '_>> {
        Box::pin(async { None })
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
    pub policy_key: Option<ring::hmac::Key>,
}
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedPolicy {
    version: u8,
    settings: PolicySettings,
    full_access_proof: Option<String>,
}
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PolicySettings {
    endpoint: String,
    permission_mode: String,
}

// A local executor override can only restrict the signed desktop grant.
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
            .is_none_or(|mode| mode == "full-access")
}

impl ClientHandler for DesktopClientHandler {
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

    fn live_permission_mode(
        &self,
    ) -> Pin<Box<dyn Future<Output = Option<PermissionMode>> + Send + '_>> {
        Box::pin(async move {
            let key = self.policy_key.as_ref()?;
            // Desktop atomically replaces this protected file on commit. Reading
            // it also works for a background engine after Desktop has quit.
            let file = self.file.with_file_name("connection.json");
            let saved = tokio::task::spawn_blocking(move || {
                let reader = std::io::BufReader::new(std::fs::File::open(file).ok()?);
                serde_json::from_reader::<_, SavedPolicy>(reader).ok()
            })
            .await
            .ok()
            .flatten();
            let full_access = saved
                .filter(|p| {
                    p.version == 1
                        && p.settings.endpoint == self.endpoint
                        && p.settings.permission_mode == "full-access"
                })
                .and_then(|p| p.full_access_proof)
                .and_then(|signature| {
                    base64::engine::general_purpose::STANDARD
                        .decode(signature)
                        .ok()
                })
                .is_some_and(|proof| {
                    ring::hmac::verify(
                        key,
                        format!("portal-desktop/full-access/{}", self.endpoint).as_bytes(),
                        &proof,
                    )
                    .is_ok()
                });
            Some(if full_access {
                PermissionMode::FullAccess
            } else {
                PermissionMode::Supervised
            })
        })
    }
    fn handle_client_command<'a>(
        &'a self,
        verb: &'a str,
        args: &'a str,
        scene_id: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
        Box::pin(async move {
            let bytes = tokio::fs::read(&self.file)
                .await
                .context("Desktop client unavailable")?;
            anyhow::ensure!(bytes.len() < 4096, "Invalid Desktop client registration");
            let registration: serde_json::Value = serde_json::from_slice(&bytes)?;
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
                "security-approve" | "capability" | "file-trash" => client,
                HOME_WEB_COMMAND => client.timeout(std::time::Duration::from_secs(40)),
                _ => client.timeout(std::time::Duration::from_secs(10)),
            };
            let mut body =
                serde_json::json!({"verb":verb,"sceneId":scene_id,"endpoint":self.endpoint});
            if verb == "capability" {
                anyhow::ensure!(
                    registration["capabilityProtocol"] == 2,
                    "Desktop capability protocol mismatch. Update Desktop and Portal together."
                );
                body["call"] = serde_json::from_str(args)?;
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
            Ok(value["text"]
                .as_str()
                .context("Invalid client response")?
                .to_string())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::PortalConfig, tools::ToolHost};
    use serde_json::json;
    use std::sync::Arc;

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
        for host in [
            ToolHost::new(&config),
            ToolHost::new(&config).with_client_handler(Arc::new(Echo)),
        ] {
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
        assert!(host
            .call(
                "portal_work",
                json!({"operation":"task.delete.help","id":"work_example"})
            )
            .await
            .is_err());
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
            json!({"operation":"task.list.help","input":r#"{"limit":2}"#}),
            json!({"operation":"task.list","input":"{}","input_json":"{}"}),
            json!({"operation":"task.list.help","input":{"limit":2}}),
            json!({"operation":"task.list.help","input_json":r#"{"limit":2}"#}),
            json!({"operation":"task.list.help","input":{},"input_json":"{}"}),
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
            policy_key: None,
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
            policy_key: None,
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
