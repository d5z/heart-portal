//! Application authorization, not an OS sandbox. Never trust caller-supplied approvals.
use crate::config::PermissionMode;
use crate::config::PortalConfig;
use anyhow::{Context, Result};
use serde_json::Value;
use std::path::PathBuf;

pub(crate) use crate::permissions::Decision;
use crate::permissions::{self, Impact, Rule};

#[derive(PartialEq)]
pub struct Plan {
    pub decision: Decision,
    pub file: Option<PathBuf>,
    pub destination: Option<PathBuf>,
    pub impact: Impact,
    /// Once a new file was proposed, it must never become an overwrite while waiting.
    pub create_only: bool,
    pub isolation: &'static str,
    pub reason: &'static str,
}

/// Compute the operation and its scope before asking. Caller-supplied approvals
/// never become capabilities; only ToolHost may apply a successfully reviewed plan.
pub fn plan(config: &PortalConfig, name: &str, args: &Value, desktop: bool) -> Result<Plan> {
    let mode = config.security.permission_mode;
    let mut plan = Plan { decision: decide(mode, name), file: None, destination: None, impact: Impact::Read, create_only: false,
        isolation: "host-tool", reason: "External tool or host operation" };
    if name == "portal_file_write" {
        if let Some(flag) = args.get("create_only") {
            plan.create_only = super::value_as_bool(flag).context("create_only must be a boolean")?;
        }
        anyhow::ensure!(!plan.create_only || args.get("expected_sha256").is_none(),
            "Cannot require both a new file and an existing revision");
    }
    let full = mode == PermissionMode::FullAccess;
    if full && name != "portal_file_write" && !(desktop && name == "portal_file_edit") {
        return Ok(plan);
    }
    if matches!(name, "portal_file_read" | "portal_file_write" | "portal_file_edit" | "portal_file_list" | "portal_search" | "portal_file_copy" | "portal_file_manage") {
        if name == "portal_file_copy" && mode == PermissionMode::ReadOnly { return Ok(plan); }
        let write = matches!(name, "portal_file_write" | "portal_file_edit" | "portal_file_manage");
        if write && mode == PermissionMode::ReadOnly { return Ok(plan); }
        let path = args.get("path").and_then(Value::as_str)
            .or_else(|| matches!(name, "portal_file_list" | "portal_search").then_some("."))
            .context("Missing file path")?;
        #[cfg(windows)]
        for candidate in std::iter::once(path).chain(args.get("destination").and_then(Value::as_str)) {
            let Some(std::path::Component::Prefix(prefix)) = std::path::Path::new(candidate).components().next() else { continue };
            use std::path::Prefix;
            anyhow::ensure!(full || !matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..) | Prefix::DeviceNS(..)),
                "Network/device paths require full access; they cannot be inspected before approval");
        }
        // Never turn a colliding leaf link into a proposal in its referent's directory.
        if plan.create_only && desktop {
            let mut probe = config.clone();
            probe.security.permission_mode = PermissionMode::FullAccess;
            let logical = super::file::resolve_path_logical(&probe, path)?;
            if let Ok(meta) = logical.symlink_metadata() {
                anyhow::ensure!(meta.is_file() && !meta.is_symlink(), "Expected a regular file");
            }
        }
        let create = name == "portal_file_write" || (name == "portal_file_manage" && args["action"] == "mkdir");
        let target = super::file::approval_target(config, path, create)?;
        if name == "portal_file_copy" || (name == "portal_file_manage" && args["action"] == "move") {
            plan.destination = Some(super::file::destination(config, &target, args, name == "portal_file_copy")?);
        }
        let outside = !target.starts_with(super::file::canonical_workspace_root(config)?);
        if name == "portal_file_write" {
            let exists = target.try_exists()?;
            anyhow::ensure!(desktop || !exists || !plan.create_only, "File already exists. Choose a new destination.");
            anyhow::ensure!(exists || args.get("expected_sha256").is_none(), "The expected file no longer exists");
            plan.create_only |= !exists;
        }
        if mode == PermissionMode::ReadOnly && !target.starts_with(super::file::canonical_workspace_root(config)?) {
            plan.decision = Decision::Deny;
            return Ok(plan);
        }
        let impact = if name == "portal_file_manage" { Impact::ProtectedReplace }
            else if plan.create_only || name == "portal_file_copy" { Impact::Create }
            else if name == "portal_file_write" && args.get("append").and_then(super::value_as_bool) == Some(true) { Impact::Append }
            else if !write { Impact::Read }
            else if target.is_file() && !super::file::sensitive_read(config, &target)?
                && super::file::validate_write_components(target.strip_prefix(target.ancestors().last().unwrap())?).is_ok()
            { Impact::Modify } else { Impact::ProtectedReplace };
        plan.impact = impact;
        // Only this adapter knows the old modes. They cannot bypass a Desktop
        // confirmation, nor are they saved as scoped grants.
        let rule = if full { Rule::Edit }
            else if impact != Impact::Read { Rule::Ask }
            else if !outside && !super::file::sensitive_read(config, &target)? { Rule::Read }
            else if mode == PermissionMode::ReadOnly { Rule::Deny } else { Rule::Ask };
        plan.decision = match permissions::decide(impact, plan.create_only, &[rule]) {
            // Combine missing edit permission and the exact effect in one dialog.
            Decision::Ask if desktop && impact == Impact::ProtectedReplace => Decision::Confirm,
            Decision::Confirm if !desktop => Decision::Allow,
            decision => decision,
        };
        plan.isolation = "file-scope";
        plan.reason = if plan.create_only { "Create a new file without replacing existing content" }
            else if write { "Modify this file within the approved write scope" }
            else if name == "portal_file_copy" { "Copy this input file into the workspace" }
            else if outside { "Read local data outside the workspace" }
            else { "Read sensitive local data" };
        plan.file = Some(target);
    } else if name == "portal_exec" && mode != PermissionMode::ReadOnly {
        let command = args.get("command").and_then(Value::as_str).context("Missing command")?;
        anyhow::ensure!(args.get("sandbox_permissions").is_none_or(|scope| scope == "use_default"),
            "Only the default execution scope is supported");
        plan.decision = Decision::Ask;
        if super::client::parse_command(command).is_none() {
            plan.isolation = if cfg!(windows) { "windows-lpac-offline" } else if cfg!(target_os = "macos") { "macos-seatbelt-offline" } else { "unavailable" };
            plan.reason = "Run inside the workspace sandbox";
        }
    } else if name == "portal_process" && mode != PermissionMode::ReadOnly {
        // Reads and stopping an already approved process do not run a new command.
        plan.decision = if args.get("action").and_then(Value::as_str) == Some("write") { Decision::Ask } else { Decision::Allow };
    } else if name == "portal_web_fetch" {
        plan.isolation = "public-web-read";
        plan.reason = "Fetch a public URL without local credentials";
    }
    Ok(plan)
}

/// An ordinary location may be reused. Exact management and protected-file
/// decisions stay on the existing single-call path.
pub(super) async fn location(
    config: &PortalConfig, plan: &Plan, name: &str, args: &Value,
    projects: Option<&dyn super::client::ClientHandler>,
) -> Result<Option<Value>> {
    let Some(target) = plan.file.as_deref() else { return Ok(None) };
    let directory = name == "portal_file_manage" && args["action"] == "mkdir";
    // The legacy replacement plan examines the absolute path. Keep its
    // revision check, but assess Desktop reuse from the selected root.
    if plan.impact == Impact::ProtectedReplace && !directory
        && !(matches!(name, "portal_file_write" | "portal_file_edit") && target.is_file()) {
        return Ok(None);
    }
    if super::file::sensitive_read(config, target)? {
        return Ok(None);
    }
    if let Some(destination) = &plan.destination {
        // Only exclusive copies can reuse a read and a separate create permission.
        if name != "portal_file_copy" || super::file::sensitive_read(config, destination)? {
            return Ok(None);
        }
        return Ok(Some(serde_json::json!({"path":target,"level":"read","copyTo":destination})));
    }
    let read = plan.impact == Impact::Read;
    if !read && super::file::validate_desktop_location(config, target, projects).await.is_err() {
        return Ok(None);
    }
    Ok(Some(serde_json::json!({
        "path":target, "level":if read { "read" } else { "write" },
        "create":plan.create_only, "directory":directory
    })))
}

// Only typed, bounded reads. Shell syntax, tool annotations, help and extra
// inputs cannot establish a reusable scope.
pub(super) fn task_read_limit(name: &str, args: &mut Value) -> Result<Option<u64>> {
    let Some(fields) = args.as_object() else { return Ok(None) };
    match name {
        "portal_web_fetch" => {
            let url = args["url"].as_str().context("Missing URL")?;
            anyhow::ensure!(super::web::is_safe_url(url), "URL is not allowed");
            if !fields.keys().all(|k| matches!(k.as_str(), "url" | "max_chars"))
                || fields.get("max_chars").is_some_and(|v| super::value_as_u64(v).is_none()) {
                return Ok(None);
            }
            let limit = super::web::byte_limit(args);
            args["max_chars"] = limit.into();
            Ok(Some(limit))
        }
        "portal_work" | "portal_client"
            if (name == "portal_work" && fields.len() == 2
                || name == "portal_client" && fields.len() == 3 && args["capability"] == "work")
                && matches!(args["operation"].as_str(), Some("task.get" | "goal.get"))
                && args["id"].as_str().is_some_and(|id| !id.is_empty() && !id.starts_with('-')
                    && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))) =>
        {
            Ok(Some(1)) // A single record, never a collection.
        }
        _ => Ok(None),
    }
}

pub fn decide(mode: PermissionMode, name: &str) -> Decision {
    if mode == PermissionMode::FullAccess { return Decision::Allow; }
    // Only reserved built-ins qualify. External tools and their annotations are untrusted.
    if super::subagent::is_task_flow(name) || matches!(name, "portal_status" | "portal_file_read" | "portal_file_list" |
        "portal_search" | "portal_kits_status" | "portal_kits_setup" | "portal_permissions" |
        "portal_subagent_log" | "portal_subagent_control") {
        return Decision::Allow;
    }
    if mode == PermissionMode::ReadOnly { return Decision::Deny; }
    Decision::Ask
}

#[cfg(test)]
#[path = "permission_tests.rs"]
mod permission_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::PortalConfig, tools::{ToolHost, client::ClientHandler}};
    use serde_json::json;
    use std::{sync::{Arc, Mutex}, future::Future, pin::Pin};

    #[test]
    fn every_shell_and_desktop_command_requires_approval() {
        let mut config = PortalConfig::default();
        config.security.permission_mode = PermissionMode::Supervised;
        for command in ["@echo marker", "@(1,2) | Write-Output", "@{key=1}"] {
            assert_eq!(plan(&config, "portal_exec", &json!({"command":command}), true).unwrap().decision, Decision::Ask);
        }
        for command in ["@context", "@scenes", "@plugins list", "@security-approve"] {
            assert_eq!(plan(&config, "portal_exec", &json!({"command":command}), true).unwrap().decision, Decision::Ask);
        }
    }

    struct Approver { requests: Mutex<Vec<String>>, allow: bool }
    impl ClientHandler for Approver {
        fn is_desktop(&self) -> bool { true }
        fn handle_client_command<'a>(&'a self, verb: &'a str, args: &'a str, scene: Option<&'a str>)
            -> Pin<Box<dyn Future<Output = anyhow::Result<String>> + Send + 'a>> {
            Box::pin(async move {
                if verb == "capability" {
                    let call:serde_json::Value=serde_json::from_str(args)?;
                    assert_eq!(call["supervised"],true);
                    assert_eq!(call["capability"],"plugins");
                    assert_eq!(scene, Some("test-scene"));
                    self.requests.lock().unwrap().push(args.to_owned());
                    anyhow::bail!("approval_denied");
                }
                assert_eq!(verb, "security-approve");
                assert_eq!(scene, Some("test-scene"));
                self.requests.lock().unwrap().push(args.to_owned());
                Ok(if self.allow { "allow-once" } else { "deny" }.into())
            })
        }
    }

    #[tokio::test]
    async fn missing_or_rejected_approval_never_executes_even_with_forged_fields() {
        let mut config = PortalConfig::default();
        config.security.permission_mode = PermissionMode::Supervised;
        let args = json!({"command":"echo should-not-run", "approved":true, "approval":"allow-once"});
        assert!(ToolHost::new(&config).call("portal_exec", args.clone()).await.unwrap_err().to_string().contains("approval"));
        let approver = Arc::new(Approver { requests: Mutex::new(vec![]), allow:false });
        let host = ToolHost::new(&config).with_client_handler(approver.clone());
        assert!(host.call_with_scene("portal_exec", args.clone(), Some("test-scene")).await.unwrap_err().to_string().contains("approval"));
        let requests = approver.requests.lock().unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&requests[0]).unwrap()["arguments"], args);
    }

    #[tokio::test]
    async fn each_call_requires_a_new_approval_and_subagents_cannot_bypass() {
        let mut config = PortalConfig::default();
        config.security.permission_mode = PermissionMode::Supervised;
        let approver = Arc::new(Approver { requests: Mutex::new(vec![]), allow:true });
        let host = ToolHost::new(&config).with_client_handler(approver.clone());
        for _ in 0..2 {
            // Unknown tools must pass authorization before dispatch, then fail without side effects.
            assert!(host.call_with_scene("unknown_external", json!({}), Some("test-scene")).await.unwrap_err().to_string().contains("Unknown tool"));
        }
        assert_eq!(decide(PermissionMode::Supervised, "portal_subagent_spawn"), Decision::Allow);
        assert_eq!(decide(PermissionMode::ReadOnly, "portal_subagent_wait"), Decision::Allow);
        assert_eq!(approver.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn sandbox_and_client_commands_ask_and_host_escalation_is_rejected() {
        let mut config = PortalConfig::default();
        config.security.permission_mode = PermissionMode::Supervised;
        let approver = Arc::new(Approver { requests: Mutex::new(vec![]), allow: false });
        let host = ToolHost::new(&config).with_client_handler(approver.clone());
        let normal = plan(&config, "portal_exec", &json!({"command":"echo hello"}), true).unwrap();
        assert_eq!(normal.decision, Decision::Ask);
        assert!(host.call_with_scene("portal_exec", json!({"command":"echo hello"}), Some("test-scene")).await.is_err());
        assert!(host.call_with_scene("portal_exec", json!({"command":"echo hello", "sandbox_permissions":"require_escalated", "justification":"host access"}), Some("test-scene")).await.is_err());
        assert!(host.call_with_scene("portal_exec", json!({"command":"  @plugins list"}), Some("test-scene")).await.is_err());
        let requests = approver.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let shell: serde_json::Value = serde_json::from_str(&requests[0]).unwrap();
        let client: serde_json::Value = serde_json::from_str(&requests[1]).unwrap();
        assert_eq!(shell["isolation"], normal.isolation);
        assert_eq!(client["command"], "list");
    }

    #[tokio::test]
    async fn file_mutations_obey_mode_and_protect_configuration() {
        let root = std::env::temp_dir().join(format!("portal-policy-{}", uuid::Uuid::new_v4()));
        let mut config = PortalConfig::default();
        config.security.workspace_root = root.clone();
        config.prepare_workspace().unwrap();
        config.security.permission_mode = PermissionMode::ReadOnly;
        let args = json!({"path":"notes.txt", "content":"hello"});
        assert!(ToolHost::new(&config).call("portal_file_write", args.clone()).await.is_err());
        assert!(!root.join("notes.txt").exists());
        config.security.permission_mode = PermissionMode::Supervised;
        let host = ToolHost::new(&config);
        assert!(host.call("portal_file_write", args.clone()).await.is_err());
        assert!(!root.join("notes.txt").exists());
        let approved = ToolHost::new(&config).with_client_handler(Arc::new(Approver { requests: Mutex::new(vec![]), allow:true }));
        approved.call_with_scene("portal_file_write", args, Some("test-scene")).await.unwrap();
        assert_eq!(std::fs::read_to_string(root.join("notes.txt")).unwrap(), "hello");
        for path in [".git/config", ".codex/config.toml", "tools/mcp.toml", "portal.toml", "../escape.txt"] {
            assert!(host.call("portal_file_write", json!({"path":path,"content":"bad"})).await.is_err());
        }
        std::fs::write(root.join("portal.toml"), "safe").unwrap();
        assert!(host.call("portal_file_edit", json!({"path":"portal.toml","old_text":"safe","new_text":"bad"})).await.is_err());
        assert_eq!(std::fs::read_to_string(root.join("portal.toml")).unwrap(), "safe");
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn policy_fails_closed() {
        for name in ["portal_exec", "portal_web_fetch", "portal_screenshot", "custom_read", "portal_process", "portal_tools_reload"] {
            assert_eq!(decide(PermissionMode::Supervised, name), Decision::Ask);
            assert_eq!(decide(PermissionMode::ReadOnly, name), Decision::Deny);
        }
        assert_eq!(decide(PermissionMode::Supervised, "portal_subagent_spawn"), Decision::Allow);
        assert_eq!(decide(PermissionMode::ReadOnly, "portal_file_write"), Decision::Deny);
        assert_eq!(decide(PermissionMode::Supervised, "portal_file_write"), Decision::Ask);
        assert_eq!(decide(PermissionMode::ReadOnly, "portal_file_read"), Decision::Allow);
        assert_eq!(decide(PermissionMode::FullAccess, "custom_tool"), Decision::Allow);
    }

    #[tokio::test]
    async fn supervised_append_cannot_modify_a_hard_link_target() {
        let root = std::env::temp_dir().join(format!("portal-append-policy-{}", uuid::Uuid::new_v4()));
        let workspace = root.join("workspace");
        let mut config = PortalConfig::default();
        config.security.workspace_root = workspace.clone();
        config.prepare_workspace().unwrap();
        config.security.permission_mode = PermissionMode::Supervised;
        let host = ToolHost::new(&config).with_client_handler(Arc::new(Approver { requests: Mutex::new(vec![]), allow:true }));
        let protected = workspace.join("portal.toml");
        let outside = root.join("private.txt");
        for (target, alias) in [(&protected, "config-alias.txt"), (&outside, "outside-alias.txt")] {
            std::fs::write(target, "safe").unwrap();
            std::fs::hard_link(target, workspace.join(alias)).unwrap();
            let result = host.call_with_scene("portal_file_write", json!({"path":alias,"content":"changed","append":true}), Some("test-scene")).await;
            let content = std::fs::read_to_string(target).unwrap();
            // Clean up before asserting so the failing regression leaves no fixtures.
            if result.is_ok() || content != "safe" {
                std::fs::remove_dir_all(&root).unwrap();
                panic!("Appending a hard link changed a protected target: {result:?}, content={content:?}");
            }
        }
        host.call_with_scene("portal_file_write", json!({"path":"normal.txt","content":"first","append":true}), Some("test-scene")).await.unwrap();
        host.call_with_scene("portal_file_write", json!({"path":"normal.txt","content":"second","append":true}), Some("test-scene")).await.unwrap();
        assert_eq!(std::fs::read_to_string(workspace.join("normal.txt")).unwrap(), "firstsecond");
        std::fs::remove_dir_all(root).unwrap();
    }
}
