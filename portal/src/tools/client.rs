//! Client commands are data requests, never shell commands.
use anyhow::{Context, Result};
#[cfg(test)]
use crate::config::PermissionMode;
use std::{borrow::Cow, future::Future, path::PathBuf, pin::Pin};

pub const HOME_WEB_COMMAND: &str = "home-web";
pub(super) const CLIENT_CAPABILITIES: &[&str] = &["work", "scene"];

// Reserve only the desktop protocol verbs. Other @ prefixes are shell syntax
// (cmd's @echo, PowerShell arrays/hashtables), including in client-managed runs.
pub fn parse_command(command: &str) -> Option<(&str, Cow<'_, str>)> {
    let command = command.trim();
    if let Some(command) = command.strip_prefix("heart-portal ") {
        let command = command.trim_start();
        let (capability, args) = command.split_once(char::is_whitespace).unwrap_or((command, ""));
        if CLIENT_CAPABILITIES.contains(&capability) {
            return Some((capability, if args.is_empty() { Cow::Borrowed("cli") }
                else { Cow::Owned(format!("cli {}", args.trim_start())) }));
        }
    }
    let command = command.strip_prefix('@')?;
    let (verb, args) = command.split_once(char::is_whitespace).unwrap_or((command, ""));
    matches!(verb, "context" | "scenes" | "work" | "plugins" | "security-approve").then_some((verb, Cow::Borrowed(args.trim())))
}

pub(super) fn capability_command(arguments: serde_json::Value, fixed_capability: Option<&str>) -> Result<String> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Call {
        capability: Option<String>,
        operation: Option<String>,
        id: Option<String>,
        input: Option<serde_json::Map<String, serde_json::Value>>,
        input_json: Option<String>,
    }
    let call: Call = serde_json::from_value(arguments)?;
    anyhow::ensure!(fixed_capability.is_none() || call.capability.is_none(), "portal_work does not take capability");
    let capability = fixed_capability.or(call.capability.as_deref()).context("Missing Desktop capability")?;
    anyhow::ensure!(CLIENT_CAPABILITIES.contains(&capability), "Unknown Desktop capability");
    let help_operation = call.operation.as_deref().and_then(|operation| operation.strip_suffix(".help"));
    if help_operation.is_some() {
        anyhow::ensure!(call.id.is_none() && call.input.is_none() && call.input_json.is_none(),
            "Pass only operation when requesting help");
    }
    // Preserve the caller's help format while sharing Work's command parser and permissions.
    let mut command = if capability == "work" { "@work tool".to_owned() }
        else { format!("heart-portal {capability}") };
    if let Some(operation) = help_operation.or(call.operation.as_deref()) {
        let (group, action) = operation.split_once('.').unwrap_or((operation, "--help"));
        anyhow::ensure!(!group.is_empty() && group.bytes().all(|byte| byte.is_ascii_lowercase())
            && !action.is_empty() && action.bytes().all(|byte| byte.is_ascii_lowercase() || byte == b'-'),
            "Use a capability group or group.action");
        command.push_str(&format!(" {group} {action}"));
        if help_operation.is_some() && action != "--help" { command.push_str(" --help"); }
    } else {
        command.push_str(" --help");
    }
    let input = match (call.input, call.input_json) {
        (Some(input), None) => Some(input),
        (None, Some(json)) => Some(serde_json::from_str(&json).context("input_json must contain a JSON object")?),
        (None, None) => None,
        _ => anyhow::bail!("Pass input_json or input, not both"),
    };
    match (call.id, input) {
        (Some(id), None) if !id.is_empty() && !id.chars().any(char::is_whitespace) => {
            command.push(' ');
            command.push_str(&id);
        }
        (None, Some(input)) => command.push_str(&format!(" --input {}", serde_json::Value::Object(input))),
        (None, None) => {},
        _ => anyhow::bail!("Pass one resource ID or one input object"),
    }
    Ok(command)
}

pub trait ClientHandler: Send + Sync {
    fn permissions(&self) -> Option<&crate::permissions::Store> { None }
    fn is_desktop(&self) -> bool { false }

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
    pub(crate) permissions: Option<crate::permissions::Store>,
    pub file: PathBuf,
    pub endpoint: String,
}

impl ClientHandler for DesktopClientHandler {
    fn permissions(&self) -> Option<&crate::permissions::Store> { self.permissions.as_ref() }
    fn is_desktop(&self) -> bool { true }

    fn handle_client_command<'a>(
        &'a self,
        verb: &'a str,
        args: &'a str,
        scene_id: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
        Box::pin(async move {
            // Queue before opening the transport, with a total approval budget
            // below the cloud's 120s deadline, including parallel tool wait time.
            static APPROVAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(70);
            let _approval = if matches!(verb, "security-approve" | "work-review" | "sandbox-review") {
                Some(tokio::time::timeout_at(deadline, APPROVAL.lock()).await
                    .context("Approval queue exceeded 70s; operation was not executed. Retry when ready to approve.")?)
            } else { None };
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
            let response = reqwest::Client::builder()
                .no_proxy().redirect(reqwest::redirect::Policy::none())
                .timeout(match verb {
                    // Desktop applies each Work and scene command's own deadline, including file pickers and confirmations.
                    "security-approve" | "device-action" | "work" | "work-review" | "sandbox-review" | "scene" => deadline.saturating_duration_since(tokio::time::Instant::now()),
                    HOME_WEB_COMMAND => std::time::Duration::from_secs(40),
                    _ => std::time::Duration::from_secs(10),
                }).build()?
                .post(format!("http://127.0.0.1:{port}/command"))
                .bearer_auth(token)
                .json(&serde_json::json!({"verb": verb, "args": args, "sceneId": scene_id, "endpoint": self.endpoint}))
                .send().await.context("Desktop client unavailable")?;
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
        fn is_desktop(&self) -> bool { true }

        fn handle_client_command<'a>(
            &'a self,
            verb: &'a str,
            args: &'a str,
            scene: Option<&'a str>,
        ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
            Box::pin(async move {
                if verb == "security-approve" { return Ok("allow-once".into()); }
                Ok(format!("{verb}|{args}|{}", scene.unwrap_or("none")))
            })
        }
    }

    #[tokio::test]
    async fn shell_at_prefixes_work_with_and_without_a_desktop_handler() {
        for command in ["@echo marker", "@(1,2) | Write-Output", "@{key=1}", "@unknown"] {
            assert!(parse_command(command).is_none());
        }
        let mut config = PortalConfig::default();
        config.security.workspace_root = std::env::temp_dir();
        // The sandbox subprocess needs the packaged executable, not the Rust test harness.
        // Verify Desktop routing here and run the sandbox in permissions-packaged.
        let mut desktop = config.clone();
        desktop.security.permission_mode = PermissionMode::Supervised;
        let plan = super::super::security::plan(&desktop, "portal_exec", &json!({"command":"@echo marker"}), true).unwrap();
        assert_ne!(plan.isolation, "host-tool");
        {
            let host = ToolHost::new(&config);
            let command = if cfg!(windows) { "@echo shell-marker" } else { "@not-a-command 2>/dev/null || printf shell-marker" };
            let result = host.call("portal_exec", json!({"command":command})).await.unwrap();
            assert_eq!(result["isError"], false);
            assert!(result["content"][0]["text"].as_str().unwrap().contains("shell-marker"));
            #[cfg(windows)] {
                let result = host.call("portal_exec", json!({"command":"@(1,2) | Write-Output", "shell":"powershell"})).await.unwrap();
                assert_eq!(result["isError"], false);
                assert!(result["content"][0]["text"].as_str().unwrap().contains("1"));
            }
        }
    }

    #[tokio::test]
    async fn service_help_is_local_read_only_and_tracks_enabled_tools() {
        let mut config = PortalConfig::default();
        config.security.permission_mode = PermissionMode::ReadOnly;
        config.tools.file = false;
        let help = json!({"operation":"/help"});
        assert!(ToolHost::new(&config).call("portal_client", help.clone()).await.is_err());
        let host = ToolHost::new(&config).with_client_handler(Arc::new(Echo));
        let reply = host.call("portal_client", help.clone()).await.unwrap();
        let catalog: serde_json::Value = serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
        let tools = catalog["built_in_tools"].as_array().unwrap();
        assert!(tools.contains(&json!("portal_client")));
        assert!(!tools.contains(&json!("portal_file_read")));
        assert!(host.call("portal_client", json!({"operation":"/help","input":{}})).await.is_err());
        assert!(host.call("portal_work", help.clone()).await.is_err());
        config.tools.exec = false;
        let disabled = ToolHost::new(&config).with_client_handler(Arc::new(Echo));
        let reply = disabled.call("portal_client", help).await.unwrap();
        let catalog: serde_json::Value = serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
        let tools = catalog["built_in_tools"].as_array().unwrap();
        assert!(tools.contains(&json!("portal_work")));
        assert!(!tools.contains(&json!("portal_exec")));
    }

    #[tokio::test]
    async fn dispatches_client_commands_and_preserves_metadata() {
        let config = PortalConfig::default();
        let host = ToolHost::new(&config).with_client_handler(Arc::new(Echo));
        for (command, expected) in [
            ("@context scene-b", "context|scene-b|scene-a"),
            ("@context <h2>x</h2>", "context|<h2>x</h2>|scene-a"),
            ("  @context\t scene-b  ", "context|scene-b|scene-a"),
            ("@scenes", "scenes||scene-a"),
            ("@work sub_one", "work|sub_one|scene-a"),
            ("heart-portal work --help", "work|cli --help|scene-a"),
            ("heart-portal work task list", "work|cli task list|scene-a"),
            ("heart-portal work", "work|cli|scene-a"),
            ("@context", "context||scene-a"),
            (
                "@plugins ; echo forbidden",
                "plugins|; echo forbidden|scene-a",
            ),
        ] {
            let request = serde_json::from_value(json!({"jsonrpc":"2.0", "id":1, "method":"tools/call",
                "params":{"name":"portal_exec", "arguments":{"command":command,"background":true}, "_meta":{"scene_id":"scene-a"}}})).unwrap();
            let response = crate::handle_request(&request, &host, "test").await;
            assert_eq!(response.result.unwrap()["content"][0]["text"], expected);
        }

        let request = serde_json::from_value(json!({"jsonrpc":"2.0", "id":2, "method":"tools/call",
            "params":{"name":"portal_client", "arguments":{"capability":"work","operation":"task.create","input":{"title":"待处理"}},
            "_meta":{"scene_id":"scene-a"}}})).unwrap();
        let response = crate::handle_request(&request, &host, "test").await;
        assert_eq!(response.result.unwrap()["content"][0]["text"], "work|tool task create --input {\"title\":\"待处理\"}|scene-a");
        let result = host.call_with_scene("portal_client", json!({
            "capability":"scene", "operation":"scene.update", "input":{"scene_id":"desktop-a","name":"项目讨论"}
        }), Some("scene-a")).await.unwrap();
        assert_eq!(result["content"][0]["text"], "scene|cli scene update --input {\"name\":\"项目讨论\",\"scene_id\":\"desktop-a\"}|scene-a");
        for (args, expected) in [
            (json!({}), "work|tool --help|scene-a"),
            (json!({"operation":"task"}), "work|tool task --help|scene-a"),
            (json!({"operation":"task.get.help"}), "work|tool task get --help|scene-a"),
            (json!({"operation":"task.get","id":"work_example"}), "work|tool task get work_example|scene-a"),
            (json!({"operation":"run.models","input":{"executor":"internal"}}), r#"work|tool run models --input {"executor":"internal"}|scene-a"#),
        ] {
            let response = host.call_with_scene("portal_work", args, Some("scene-a")).await.unwrap();
            assert_eq!(response["content"][0]["text"], expected);
        }
        assert!(host.call("portal_work", json!({"capability":"plugins"})).await.is_err());
        assert!(host.call("portal_work", json!({"operation":"task.delete.help","id":"work_example"})).await.is_err());
        assert!(host.call("portal_client", json!({"capability":"plugins","operation":"task.list"})).await.is_err());
        assert!(host.call("portal_client", json!({"capability":"work","operation":"task.list && echo invalid"})).await.is_err());

        let mut restricted = PortalConfig::default();
        restricted.security.permission_mode = PermissionMode::ReadOnly;
        let host = ToolHost::new(&restricted).with_client_handler(Arc::new(Echo));
        assert!(host.call("portal_client", json!({"capability":"work","operation":"task.create","input":{"title":"Denied"}})).await.is_err());
        assert!(host.call("portal_work", json!({"operation":"task.create","input":{"title":"Denied"}})).await.is_err());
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
    async fn disabling_commands_preserves_desktop_capabilities_and_session_controls() {
        let mut config = PortalConfig::default();
        config.tools.exec = false;
        config.security.permission_mode = PermissionMode::FullAccess;
        let host = ToolHost::new(&config).with_client_handler(Arc::new(Echo));
        let tools = host.list_builtin_tools();
        assert!(!tools.iter().any(|tool| tool.name == "portal_exec"));
        assert!(tools.iter().any(|tool| tool.name == "portal_work"));
        let process = tools.iter().find(|tool| tool.name == "portal_process").unwrap();
        let actions = process.input_schema["properties"]["action"]["enum"].as_array().unwrap();
        assert!(actions.contains(&json!("kill")) && !actions.contains(&json!("write")));
        host.call("portal_process", json!({"action":"list"})).await.unwrap();
        for action in ["write", "unknown"] {
            let err = host.call("portal_process", json!({"action":action})).await.unwrap_err();
            assert!(err.to_string().contains("disabled"));
        }
        for (tool, args) in [
            ("portal_work", json!({"operation":"task.list"})),
            ("portal_client", json!({"capability":"work","operation":"task.list"})),
        ] {
            let result = host.call_with_scene(tool, args, Some("owner")).await.unwrap();
            assert_eq!(result["content"][0]["text"], "work|tool task list|owner");
        }
        let err = host.call("portal_exec", json!({"command":"echo disabled"})).await.unwrap_err();
        assert!(err.to_string().contains("disabled"));
    }

    #[tokio::test]
    async fn approval_queue_waits_before_starting_transport_and_does_not_block_reads() {
        use axum::{routing::post, Json, Router};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (arrived, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let gate = release.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/command", post(move |Json(body): Json<serde_json::Value>| {
                let arrived = arrived.clone(); let gate = gate.clone();
                async move {
                    let verb = body["verb"].as_str().unwrap().to_owned();
                    arrived.send(verb.clone()).unwrap();
                    if verb == "security-approve" { gate.acquire().await.unwrap().forget(); }
                    Json(json!({"text":"allow-once"}))
                }
            }))).await.unwrap();
        });
        let file = std::env::temp_dir().join(format!("portal-approval-{}.json", uuid::Uuid::new_v4()));
        tokio::fs::write(&file, json!({"port":port,"token":"fixture"}).to_string()).await.unwrap();
        let handler = Arc::new(DesktopClientHandler { permissions: None, file: file.clone(), endpoint: "https://fixture.test/a".into() });
        let first_handler = handler.clone();
        let first = tokio::spawn(async move { first_handler.handle_client_command("security-approve", "{}", None).await });
        assert_eq!(requests.recv().await.unwrap(), "security-approve");
        let second_handler = handler.clone();
        let second = tokio::spawn(async move { second_handler.handle_client_command("security-approve", "{}", None).await });
        handler.handle_client_command("context", "", None).await.unwrap();
        assert_eq!(requests.recv().await.unwrap(), "context");
        assert!(tokio::time::timeout(std::time::Duration::from_millis(50), requests.recv()).await.is_err());
        release.add_permits(1);
        assert_eq!(first.await.unwrap().unwrap(), "allow-once");
        assert_eq!(requests.recv().await.unwrap(), "security-approve");
        release.add_permits(1);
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
                assert_eq!(body, json!({"verb":"context", "args":"scene-b", "sceneId":"scene-a", "endpoint":"https://fixture.test/a"}));
                Json(json!({"text":"跨场景历史"}))
            }))).await.unwrap();
        });
        let file =
            std::env::temp_dir().join(format!("portal-client-{}.json", uuid::Uuid::new_v4()));
        tokio::fs::write(
            &file,
            json!({"port":port,"token":"fixture-capability"}).to_string(),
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
                .handle_client_command("context", "scene-b", Some("scene-a"))
                .await
                .unwrap(),
            "跨场景历史"
        );
        tokio::fs::remove_file(file).await.unwrap();
        assert!(handler
            .handle_client_command("context", "scene-b", None)
            .await
            .unwrap_err()
            .to_string()
            .contains("unavailable"));
        server.abort();
    }
}
