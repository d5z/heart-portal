//! Custom MCP tools — being-defined tools loaded from workspace/tools/mcp.toml.
//!
//! Portal acts as MCP supervisor: spawns stdio MCP servers that the being defines,
//! discovers their tools, and proxies calls through to Hearth.
//!
//! This gives beings the same DIY tool experience as local MCP servers.
//!
//! **Trust boundary:** `mcp.toml` lives in the workspace. Anyone who can edit it can define
//! arbitrary processes for Portal to spawn — treat workspace write access as equivalent to
//! Portal execution privileges.

use anyhow::Result;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::mcp::{McpClient, McpServerConfig, McpToolInfo};

use super::ToolInfo;

/// Manages custom MCP tools defined by the being.
#[derive(Clone)]
pub struct CustomToolHost {
    active: Arc<Mutex<Registration>>,
}

#[derive(Default)]
struct Registration {
    client: Option<Arc<McpClient>>,
    routes: Vec<(ToolInfo, String)>,
    permits: std::collections::HashMap<String, String>,
}

impl CustomToolHost {
    pub fn new() -> Self {
        Self {
            active: Default::default(),
        }
    }

    pub async fn shutdown(&self) {
        let previous = std::mem::take(&mut *self.active.lock().await);
        if let Some(client) = previous.client {
            client.abort();
        }
    }

    pub(super) async fn disable(&self, name: &str) {
        let mut state = self.active.lock().await;
        state.permits.remove(name);
        state.routes.retain(|(_, owner)| owner != name);
        if let Some(client) = &state.client {
            client.abort_server(name);
        }
    }

    pub(super) async fn registered(&self, name: &str, permit: &str) -> Vec<ToolInfo> {
        let state = self.active.lock().await;
        if state
            .permits
            .get(name)
            .is_none_or(|current| current != permit)
        {
            return vec![];
        }
        state
            .routes
            .iter()
            .filter(|(_, owner)| owner == name)
            .map(|(tool, _)| tool.clone())
            .collect()
    }

    pub(super) async fn permitted_tool(
        &self,
        name: &str,
    ) -> Option<super::local_access::LocalOperation> {
        let state = self.active.lock().await;
        let (tool, owner) = state.routes.iter().find(|(tool, _)| tool.name == name)?;
        Some(super::local_access::LocalOperation {
            kit: false,
            app: owner.clone(),
            tool: tool.clone(),
            permit: state.permits.get(owner)?.clone(),
        })
    }

    /// Load custom tools from workspace/tools/mcp.toml.
    /// Format is the same as Heart's mcp-servers.toml:
    ///
    /// ```toml
    /// [[servers]]
    /// name = "my-tool"
    /// command = ["node", "my-tool.js"]
    ///
    /// [[servers]]
    /// name = "another"
    /// command = ["python3", "another.py"]
    /// ```
    pub(super) fn configured(workspace_root: &Path) -> Result<Vec<McpServerConfig>> {
        let config_path = workspace_root.join("tools").join("mcp.toml");

        if !config_path.try_exists()? {
            return Ok(vec![]);
        }
        let content = crate::bounded_file::text(&config_path, 256 * 1024)?;
        parse_custom_mcp_config(&content, workspace_root)
    }

    pub(super) async fn load(
        &self,
        configs: Vec<McpServerConfig>,
        permits: std::collections::HashMap<String, String>,
    ) -> Result<usize> {
        if configs.is_empty() {
            info!("No custom MCP servers configured");
            return Ok(0);
        }

        for cfg in &configs {
            warn!("Starting custom MCP server '{}'", cfg.name);
        }

        info!("Connecting to {} custom MCP servers...", configs.len());
        let client = McpClient::connect_all(configs).await?;

        if client.connection_count() == 0 {
            warn!("No custom MCP servers connected successfully");
            return Ok(0);
        }

        // Discover tools
        let discovered: Vec<(String, McpToolInfo)> = client.discover_tools().await;
        let tool_count = discovered.len();

        if tool_count == 0 {
            info!("Custom MCP servers connected but no tools discovered");
            return Ok(0);
        }

        // Build tool list and route map
        let mut routes = Vec::new();

        for (server_name, tool_info) in &discovered {
            // No prefix — Cortex MCP adapter adds "portal_" automatically.
            // Being defines "hello_world" → becomes "portal_hello_world" at Hearth.
            let tool = ToolInfo {
                name: tool_info.name.clone(),
                description: tool_info.description.clone(),
                input_schema: tool_info.input_schema.clone(),
            };
            routes.push((tool, server_name.clone()));
        }
        *self.active.lock().await = Registration {
            client: Some(Arc::new(client)),
            routes,
            permits,
        };
        Ok(tool_count)
    }

    /// List all custom tools
    pub async fn list_tools(&self) -> Vec<ToolInfo> {
        self.active
            .lock()
            .await
            .routes
            .iter()
            .map(|(tool, _)| tool.clone())
            .collect()
    }

    pub async fn has_tool(&self, name: &str) -> bool {
        self.active
            .lock()
            .await
            .routes
            .iter()
            .any(|(tool, _)| tool.name == name)
    }

    pub async fn tool_match_count(&self, name: &str) -> usize {
        let name = name.replace('-', "_");
        self.active
            .lock()
            .await
            .routes
            .iter()
            .filter(|(tool, _)| tool.name.replace('-', "_") == name)
            .count()
    }

    pub(super) async fn call(
        &self,
        tool_name: &str,
        arguments: Value,
        reviewed: Option<&super::local_access::LocalOperation>,
        can_submit: impl FnOnce() -> bool + Send,
    ) -> Result<Value> {
        let (server_name, client_arc) = {
            let state = self.active.lock().await;
            let (tool, name) = state
                .routes
                .iter()
                .find(|(tool, _)| tool.name == tool_name)
                .ok_or_else(|| anyhow::anyhow!("Unknown custom tool: {}", tool_name))?;
            anyhow::ensure!(
                match reviewed {
                    Some(approval) =>
                        !approval.kit
                            && &approval.app == name
                            && &approval.tool == tool
                            && state.permits.get(name) == Some(&approval.permit),
                    None => !state.permits.contains_key(name),
                },
                "Custom tool permission changed"
            );
            (
                name.clone(),
                state
                    .client
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("Custom MCP client not initialized"))?,
            )
        };

        // Tool name matches MCP server's tool name directly (no prefix stripping needed)
        let real_name = tool_name;

        debug!(
            "Proxying {} → server '{}' tool '{}'",
            tool_name, server_name, real_name
        );
        let result = client_arc
            .call_tool(&server_name, real_name, arguments, can_submit)
            .await?;

        // Wrap in MCP content format. Avoid double-encoding JSON: if the MCP server returned a
        // single text block, use its `text` string as-is (so valid JSON from the tool stays one
        // JSON document in the outer `text` field). Only serialize the full `content` value when
        // we need multiple blocks or non-text shapes.
        let text = match result.get("content") {
            Some(content) => mcp_content_to_display_text(content)?,
            None => serde_json::to_string(&result)?,
        };

        let is_error = result
            .get("isError")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        Ok(serde_json::json!({
            "content": [{"type": "text", "text": text}],
            "isError": is_error
        }))
    }
}

/// Flatten MCP `content` into a single display string for Portal's text tool result.
fn mcp_content_to_display_text(content: &Value) -> Result<String> {
    let Some(arr) = content.as_array() else {
        return Ok(serde_json::to_string(content)?);
    };

    if arr.is_empty() {
        return Ok("".to_string());
    }

    if arr.len() == 1 {
        if let Some(obj) = arr[0].as_object() {
            if obj.get("type").and_then(|v| v.as_str()) == Some("text") {
                if let Some(t) = obj.get("text").and_then(|v| v.as_str()) {
                    return Ok(t.to_string());
                }
            }
        }
    }

    let mut parts = Vec::<String>::new();
    for block in arr {
        if let Some(obj) = block.as_object() {
            if obj.get("type").and_then(|v| v.as_str()) == Some("text") {
                if let Some(t) = obj.get("text").and_then(|v| v.as_str()) {
                    parts.push(t.to_string());
                    continue;
                }
            }
        }
        parts.push(serde_json::to_string(block)?);
    }
    Ok(parts.join("\n"))
}

/// Reject shell metacharacters in the base command (first argv element), not in arguments.
fn command_base_has_shell_metachar(cmd: &str) -> bool {
    cmd.chars()
        .any(|c| matches!(c, ';' | '|' | '&' | '`' | '$' | '(' | ')' | '>' | '<'))
}

/// Parse workspace/tools/mcp.toml into McpServerConfig list.
/// Resolves relative commands against the tools/ directory.
fn parse_custom_mcp_config(content: &str, workspace_root: &Path) -> Result<Vec<McpServerConfig>> {
    #[derive(serde::Deserialize)]
    struct McpConfig {
        #[serde(default)]
        servers: Vec<ServerEntry>,
    }

    #[derive(serde::Deserialize)]
    struct ServerEntry {
        name: String,
        #[serde(default)]
        command: Vec<String>,
        #[serde(default)]
        env: std::collections::HashMap<String, String>,
    }

    let config: McpConfig = toml::from_str(content)?;
    anyhow::ensure!(config.servers.len() <= 32, "Too many custom MCP servers");
    let mut names = std::collections::HashSet::new();
    anyhow::ensure!(
        config.servers.iter().all(|s| !s.name.is_empty()
            && s.name.len() <= 128
            && !s.name.chars().any(char::is_control)
            && s.command.len() <= 64
            && names.insert(&s.name)),
        "Invalid or duplicate custom MCP server name/command"
    );
    let tools_dir = workspace_root.join("tools");

    let mut configs = Vec::new();
    for server in config.servers {
        if server.command.is_empty() {
            warn!(
                "Custom MCP server '{}' has no command, skipping",
                server.name
            );
            continue;
        }

        if command_base_has_shell_metachar(&server.command[0]) {
            anyhow::bail!(
                "Custom MCP server '{}' command path contains shell metacharacters: {:?}",
                server.name,
                server.command[0]
            );
        }

        // Resolve the first command element relative to tools/ dir if it's a relative path
        let mut command = server.command;
        if !std::path::Path::new(&command[0]).is_absolute() {
            // It's a script name — resolve relative to tools/
            let resolved = tools_dir.join(&command[0]);
            if resolved.exists() {
                command[0] = resolved.to_string_lossy().to_string();
            }
        }

        // Always set CWD to tools/ directory via env
        let mut env = server.env;
        env.entry("PORTAL_TOOLS_DIR".to_string())
            .or_insert_with(|| tools_dir.to_string_lossy().to_string());

        configs.push(McpServerConfig {
            name: server.name,
            command,
            env,
            cwd: Some(tools_dir.clone()),
        });
    }

    Ok(configs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_new_schema_on_the_same_server_invalidates_an_open_review() {
        let host = CustomToolHost::new();
        let tool = ToolInfo {
            name: "export".into(),
            description: "Export report".into(),
            input_schema: serde_json::json!({"type":"object"}),
        };
        {
            let mut state = host.active.lock().await;
            state.routes.push((tool, "reports".into()));
            state.permits.insert("reports".into(), "unchanged".into());
        }
        let reviewed = host.permitted_tool("export").await.unwrap();
        host.active.lock().await.routes[0].0.input_schema["required"] =
            serde_json::json!(["destination"]);
        let error = host
            .call("export", serde_json::json!({}), Some(&reviewed), || true)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "Custom tool permission changed");
    }

    #[test]
    fn local_executables_are_resolved_without_guessing_runtime_names() {
        let root = crate::kits::tests::TestKits::new();
        let tools = root.0.join("tools");
        std::fs::create_dir(&tools).unwrap();
        for name in ["my-nodejs-wrapper", "python-adapter", "node"] {
            std::fs::write(tools.join(name), "fixture").unwrap();
            let input = format!("[[servers]]\nname='fixture'\ncommand=['{name}']\n");
            let configs = parse_custom_mcp_config(&input, &root.0).unwrap();
            assert_eq!(Path::new(&configs[0].command[0]), tools.join(name));
        }
        let configs =
            parse_custom_mcp_config("[[servers]]\nname='fixture'\ncommand=['python3']", &root.0)
                .unwrap();
        assert_eq!(configs[0].command[0], "python3");
    }

    #[test]
    fn command_base_metachar_detection() {
        assert!(command_base_has_shell_metachar("node;evil"));
        assert!(!command_base_has_shell_metachar("node"));
        assert!(!command_base_has_shell_metachar("/usr/bin/node"));
    }

    #[test]
    fn parse_rejects_metachar_in_command_path() {
        let toml = r#"
[[servers]]
name = "bad"
command = ["node;rm", "-e", "1"]
"#;
        let err = parse_custom_mcp_config(toml, Path::new("/tmp")).unwrap_err();
        assert!(err.to_string().contains("shell metacharacters"));
    }
}
