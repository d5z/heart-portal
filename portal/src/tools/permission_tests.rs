use super::*;
use crate::tools::{ToolHost, client::ClientHandler};
use serde_json::json;
use std::{future::Future, pin::Pin, sync::{Arc, Mutex}};

struct Fixture(PathBuf);
impl Drop for Fixture { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }
fn fixture(mode: PermissionMode) -> (Fixture, PortalConfig) {
    let root = std::env::temp_dir().join(format!("portal-permissions-{}", uuid::Uuid::new_v4()));
    let mut config = PortalConfig::default();
    config.security.workspace_root = root.join("workspace");
    config.security.permission_mode = mode;
    config.kits_enabled = false;
    config.subagent.enabled = false;
    config.prepare_workspace().unwrap();
    (Fixture(root), config)
}
struct Approver(Mutex<Vec<Value>>, bool);
impl ClientHandler for Approver {
    fn handle_client_command<'a>(&'a self, verb: &'a str, args: &'a str, _scene: Option<&'a str>)
        -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
        Box::pin(async move {
            assert_eq!(verb, "security-approve");
            self.0.lock().unwrap().push(serde_json::from_str(args).unwrap());
            Ok(if self.1 { "allow-once" } else { "deny" }.into())
        })
    }
}

#[tokio::test]
async fn desktop_execution_uses_only_the_current_authenticated_policy() -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct Desktop {
        full: AtomicBool,
        enabled: AtomicBool,
        restrict: AtomicBool,
    }
    impl ClientHandler for Desktop {
        fn is_desktop(&self) -> bool { true }
        fn supervise_subagent(&self) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
            Box::pin(async { self.restrict.load(Ordering::Relaxed) })
        }
        fn execution_policy<'a>(&'a self, task: Option<&'a str>)
            -> Pin<Box<dyn Future<Output = Option<crate::tools::client::ExecutionPolicy>> + Send + 'a>> {
            Box::pin(async move {
                assert!(task.is_none() || task == Some("sub_test"));
                Some(crate::tools::client::ExecutionPolicy {
                    resource_access: false,
                    full_access: self.full.load(Ordering::Relaxed),
                    allow_exec: self.enabled.load(Ordering::Relaxed),
                })
            })
        }
        fn handle_client_command<'a>(&'a self, verb: &'a str, _: &'a str, _: Option<&'a str>)
            -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
            assert_eq!(verb, "security-approve");
            self.full.store(true, Ordering::Relaxed);
            Box::pin(async { Ok("use-current-mode".into()) })
        }
    }
    async fn mode(host: &ToolHost) -> Result<Value> {
        let reply = host.call("portal_status", json!({})).await?;
        let status: Value = serde_json::from_str(reply["content"][0]["text"].as_str().unwrap())?;
        Ok(status["authorization"].clone())
    }
    for initial in [PermissionMode::Supervised, PermissionMode::FullAccess, PermissionMode::ReadOnly] {
        let (_root, config) = fixture(initial);
        let desktop = Arc::new(Desktop { full: true.into(), enabled: true.into(), restrict: false.into() });
        let mut host = ToolHost::new(&config).with_client_handler(desktop.clone());
        let command = json!({"command":"echo ok"});
        if initial == PermissionMode::ReadOnly {
            host.authenticated_relay = true;
            assert_eq!(mode(&host).await?["command_backend"], "disabled");
            assert!(host.call("portal_exec", command).await.is_err());
            continue;
        }
        assert_eq!(mode(&host).await?["permission_mode"], "Supervised");
        host.authenticated_relay = true;
        assert_eq!(mode(&host).await?["command_backend"], "host");
        assert!(host.call("portal_exec", json!({"command":"echo ok","sandbox_permissions":"require_escalated"})).await.is_err());
        assert!(host.call("portal_exec", json!({"command":"@security-mode"})).await.is_err());
        desktop.enabled.store(false, Ordering::Relaxed);
        assert_eq!(mode(&host).await?["command_backend"], "disabled");
        assert!(host.call("portal_exec", command.clone()).await.is_err());
        desktop.enabled.store(true, Ordering::Relaxed);
        desktop.full.store(false, Ordering::Relaxed);
        assert_eq!(mode(&host).await?["permission_mode"], "Supervised");
        // A permission change during review cannot upgrade the pending command.
        assert!(host.call("portal_exec", command).await.is_err());
        assert_eq!(mode(&host).await?["command_backend"], "host");
        host.authenticated_relay = false;
        host.approval_task = Some("sub_test".into());
        assert_eq!(mode(&host).await?["command_backend"], "host");
        desktop.restrict.store(true, Ordering::Relaxed);
        assert_eq!(mode(&host).await?["command_backend"], "host");
        desktop.full.store(false, Ordering::Relaxed);
        assert_eq!(mode(&host).await?["permission_mode"], "Supervised");
    }
    Ok(())
}

#[tokio::test]
async fn approval_to_create_never_changes_into_permission_to_replace_or_append() {
    struct ConcurrentWriter;
    impl ClientHandler for ConcurrentWriter {
        fn handle_client_command<'a>(&'a self, verb: &'a str, args: &'a str, _: Option<&'a str>)
            -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
            Box::pin(async move {
                assert_eq!(verb, "security-approve");
                let request: Value = serde_json::from_str(args)?;
                assert_eq!(request["arguments"]["create_only"], true);
                std::fs::write(request["target"].as_str().unwrap(), "user version")?;
                Ok("allow-once".into())
            })
        }
    }
    let (_fixture, config) = fixture(PermissionMode::Supervised);
    let host = ToolHost::new(&config).with_client_handler(Arc::new(ConcurrentWriter));
    for (name, append) in [("report.md", false), ("整理清单.csv", true)] {
        let args = json!({"path":name, "content":"candidate", "append":append, "create_only":false});
        assert!(host.call("portal_file_write", args).await.is_err());
        assert_eq!(std::fs::read_to_string(config.security.workspace_root.join(name)).unwrap(), "user version");
    }
}

#[tokio::test]
async fn consent_does_not_follow_replaced_sources_or_destination_directories() {
    struct Swap(PathBuf);
    impl ClientHandler for Swap {
        fn handle_client_command<'a>(&'a self, verb: &'a str, _: &'a str, _: Option<&'a str>)
            -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
            Box::pin(async move {
                assert_eq!(verb, "security-approve");
                let original = self.0.with_extension("original");
                std::fs::rename(&self.0, &original)?;
                if original.is_dir() { std::fs::create_dir(&self.0)?; }
                else { std::fs::write(&self.0, "other")?; }
                Ok("allow-once".into())
            })
        }
    }
    for tool in ["portal_file_write", "portal_file_copy"] {
        let (root, config) = fixture(PermissionMode::Supervised);
        let folder = config.security.workspace_root.join("输出");
        std::fs::create_dir(&folder).unwrap();
        let source = root.0.join("input.txt");
        std::fs::write(&source, "first").unwrap();
        let target = folder.join("nested").join("result.txt");
        let host = ToolHost::new(&config).with_client_handler(Arc::new(Swap(folder.clone())));
        let args = if tool == "portal_file_copy" { json!({"path":source, "destination":target}) }
            else { json!({"path":target, "content":"new"}) };
        let err = host.call(tool, args).await.unwrap_err();
        assert!(err.to_string().contains("changed"), "{err}");
        assert!(!folder.join("nested").exists());
        let host = ToolHost::new(&config).with_client_handler(Arc::new(Swap(source.clone())));
        let args = if tool == "portal_file_copy" { json!({"path":source, "destination":target}) }
            else { json!({"path":source, "content":"new", "append":true}) };
        let err = host.call(tool, args).await.unwrap_err();
        assert!(err.to_string().contains("changed"), "{err}");
        assert_eq!(std::fs::read_to_string(source).unwrap(), "other");
        assert!(!target.exists());
    }
}

#[tokio::test]
async fn unbound_desktop_replacements_require_consent_and_unchanged_file() {
    struct Desktop(std::sync::atomic::AtomicUsize);
    impl ClientHandler for Desktop {
        fn is_desktop(&self) -> bool { true }
        fn handle_client_command<'a>(&'a self, verb: &'a str, args: &'a str, _: Option<&'a str>)
            -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
            Box::pin(async move {
                assert_eq!(verb, "security-approve");
                let request: Value = serde_json::from_str(args)?;
                assert_eq!(request["confirmReplacement"], true);
                assert!(request.get("livePermissionMode").is_none());
                match self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 => return Ok("use-current-mode".into()),
                    1 => std::fs::write(request["target"].as_str().unwrap(), "changed by user")?,
                    2 => return Ok("deny".into()),
                    _ => {}
                }
                Ok("allow-once".into())
            })
        }
    }
    for mode in [PermissionMode::Supervised, PermissionMode::FullAccess] {
        let (_root, config) = fixture(mode);
        let path = config.security.workspace_root.join("draft.txt");
        std::fs::write(&path, "draft").unwrap();
        let desktop = Arc::new(Desktop(0.into()));
        let host = ToolHost::new(&config).with_client_handler(desktop.clone());
        let write = json!({"path":"draft.txt","content":"new"});
        assert!(host.call("portal_file_write", write.clone()).await.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "draft");
        assert!(host.call("portal_file_write", write.clone()).await.is_err());
        assert!(host.call("portal_file_edit", json!({"path":"draft.txt","old_text":"user","new_text":"model"})).await.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "changed by user");
        host.call("portal_file_write", write).await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(desktop.0.load(std::sync::atomic::Ordering::SeqCst), 4);
    }
}

#[tokio::test]
async fn empty_revision_creates_only_new_files() -> Result<()> {
    for mode in [PermissionMode::Supervised, PermissionMode::FullAccess] {
        let (_root, config) = fixture(mode);
        let approve = Arc::new(Approver(Mutex::default(), true));
        let host = ToolHost::new(&config).with_client_handler(approve.clone());
        let cases = [("project/source", Some(true)), ("project/notes", Some(false)), ("project/draft", None)];
        for (name, flag) in cases {
            let mut args = json!({"path":name,"content":"first","expected_sha256":""});
            if let Some(flag) = flag {
                args["create_only"] = flag.into();
            }
            host.call("portal_file_write", args.clone()).await?;
            let mut overwrite = args;
            overwrite["content"] = "second".into();
            assert!(host.call("portal_file_write", overwrite).await.is_err());
            assert_eq!(std::fs::read_to_string(config.security.workspace_root.join(name))?, "first");
        }
        let prompts = approve.0.lock().unwrap();
        assert_eq!(prompts.len(), if mode == PermissionMode::FullAccess { 0 } else { cases.len() });
    }
    Ok(())
}

#[tokio::test]
async fn mkdir_accepts_empty_optional_fields() -> Result<()> {
    let (_root, config) = fixture(PermissionMode::Supervised);
    let approve = Arc::new(Approver(Mutex::default(), true));
    let host = ToolHost::new(&config).with_client_handler(approve.clone());
    let args = json!({"action":"mkdir","path":"project","destination":"","expected_sha256":"",
        "operations":[],"request_id":"mkdir_project"});
    host.call("portal_file_manage", args.clone()).await?;
    assert_eq!(host.call("portal_file_manage", args).await?["replayed"], true);
    let changed = json!({"action":"mkdir","path":"project","request_id":"mkdir_project"});
    assert!(host.call("portal_file_manage", changed).await.unwrap_err().to_string().contains("request_conflict"));
    let batch = json!({"operations":[
        {"action":"mkdir","path":"project/src","destination":"","expected_sha256":""}
    ]});
    let result = host.call("portal_file_manage", batch).await?;
    assert_eq!(result["isError"], false);
    assert!(config.security.workspace_root.join("project/src").is_dir());
    assert_eq!(approve.0.lock().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn empty_fields_do_not_relax_conflicting_operations() {
    let (_root, config) = fixture(PermissionMode::FullAccess);
    let host = ToolHost::new(&config);
    let existing = config.security.workspace_root.join("existing");
    std::fs::write(&existing, "original").unwrap();
    for args in [
        json!({"action":"mkdir","path":"","operations":[{"action":"mkdir","path":"","destination":"other"}]}),
        json!({"action":"mkdir","path":"dir","operations":[{"action":"mkdir","path":"other"}]}),
        json!({"action":"mkdir","path":"dir","destination":"other"}),
        json!({"action":"mkdir","path":"dir","expected_sha256":"invalid"}),
        json!({"action":"mkdir","path":"dir","unknown":""}),
        json!({"action":"move","path":"existing","destination":"other","expected_sha256":""}),
        json!({"action":"trash","path":"existing","expected_sha256":""}),
        json!({"operations":[]}),
    ] {
        assert!(host.call("portal_file_manage", args).await.is_err());
    }
    for args in [
        json!({"path":"existing","content":"data","expected_sha256":""}),
        json!({"path":"new","content":"data","expected_sha256":"","create_only":1}),
        json!({"path":"new","content":"data","expected_sha256":"invalid","create_only":true}),
        json!({"path":"new","content":"data","expected_sha256":"a".repeat(64)}),
    ] {
        assert!(host.call("portal_file_write", args).await.is_err());
    }
    assert_eq!(std::fs::read_to_string(existing).unwrap(), "original");
    for name in ["dir", "other", "new"] {
        assert!(!config.security.workspace_root.join(name).exists());
    }
}

#[tokio::test]
async fn create_only_is_a_restriction_even_in_full_access() {
    let (_fixture, config) = fixture(PermissionMode::FullAccess);
    let host = ToolHost::new(&config);
    let args = json!({"path":"deliveries/new.md", "content":"first", "create_only":true});
    let (a, b) = tokio::join!(host.call("portal_file_write", args.clone()), host.call("portal_file_write", args));
    assert_ne!(a.is_ok(), b.is_ok());
    let receipt = a.or(b).unwrap();
    assert_eq!(receipt["bytes"], 5);
    for flag in [json!(true), json!("true"), json!(1), Value::Null] {
        assert!(host.call("portal_file_write", json!({"path":"deliveries/new.md","content":"wrong","create_only":flag})).await.is_err());
    }
    assert_eq!(std::fs::read_to_string(config.security.workspace_root.join("deliveries/new.md")).unwrap(), "first");
}

#[tokio::test]
async fn desktop_rejects_legacy_mode_responses_and_capture() {
    struct Queued;
    impl ClientHandler for Queued {
        fn is_desktop(&self) -> bool { true }
        fn handle_client_command<'a>(&'a self, verb: &'a str, _: &'a str, _: Option<&'a str>)
            -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
            assert_eq!(verb, "security-approve");
            Box::pin(async { Ok("use-current-mode".into()) })
        }
    }
    for mode in [PermissionMode::Supervised, PermissionMode::FullAccess] {
        let (_root, config) = fixture(mode);
        let host = ToolHost::new(&config).with_client_handler(Arc::new(Queued));
        assert!(host.call("portal_file_write", json!({"path":"report.txt","content":"ready"})).await.is_err());
        assert!(!config.security.workspace_root.join("report.txt").exists());
        assert!(!host.list_builtin_tools().iter().any(|t| t.name == "portal_screenshot"));
        assert!(host.call("portal_screenshot", json!({})).await.is_err());
        for name in ["portal_clipboard", "portal_browser_selection"] {
            let error = host.call(name, json!({})).await.unwrap_err();
            assert_eq!(error.to_string(), format!("Unknown tool: {name}"));
        }
    }
}

#[tokio::test]
async fn remote_subagent_setup_still_requires_approval() {
    for mode in [PermissionMode::ReadOnly, PermissionMode::Supervised] {
        let (_f, config) = fixture(mode);
        let error = ToolHost::new(&config).call("portal_subagent_setup", json!({})).await.unwrap_err();
        assert!(error.to_string().contains(if mode == PermissionMode::ReadOnly { "denied by permission mode" } else { "approval" }));
    }
}

#[tokio::test]
async fn stages_external_input_without_shell_or_model_roundtrip_and_restricts_destination() {
    let (f, config) = fixture(PermissionMode::Supervised);
    let source = f.0.join("source.bin");
    std::fs::write(&source, [0, 1, 128, 255]).unwrap();
    let denied = ToolHost::new(&config);
    assert!(denied.call("portal_file_copy", json!({"path":source})).await.is_err());
    assert!(!config.security.workspace_root.join("inputs/source.bin").exists());
    let host = ToolHost::new(&config).with_client_handler(Arc::new(Approver(Mutex::new(vec![]), true)));
    let copied = host.call("portal_file_copy", json!({"path":source})).await.unwrap();
    assert_eq!(copied["bytes"], 4);
    assert_eq!(std::fs::read(config.security.workspace_root.join("inputs/source.bin")).unwrap(), [0, 1, 128, 255]);
    assert!(host.call("portal_file_copy", json!({"path":source})).await.is_err());
    for destination in ["../escaped.bin", ".git/config", "portal.toml"] {
        assert!(host.call("portal_file_copy", json!({"path":source,"destination":destination})).await.is_err());
    }
    let secret = f.0.join(".env");
    std::fs::write(&secret, "secret").unwrap();
    assert!(denied.call("portal_file_copy", json!({"path":secret,"destination":"inputs/env.txt"})).await.is_err());
    assert!(!config.security.workspace_root.join("inputs/env.txt").exists());
    let approver = Arc::new(Approver(Mutex::new(vec![]), true));
    let approved = ToolHost::new(&config).with_client_handler(approver.clone());
    approved.call("portal_file_copy", json!({"path":secret,"destination":"inputs/env.txt"})).await.unwrap();
    assert_eq!(approver.0.lock().unwrap().len(), 1);
    assert!(approved.call("portal_file_copy", json!({"path":secret,"destination":"../escaped.txt"})).await.is_err());
    let mut readonly = config.clone();
    readonly.security.permission_mode = PermissionMode::ReadOnly;
    assert!(ToolHost::new(&readonly).call("portal_file_copy", json!({"path":source,"destination":"inputs/readonly.bin"})).await.is_err());
}

#[tokio::test]
async fn external_reads_and_writes_require_exact_single_call_approval() {
    for mode in [PermissionMode::Supervised] {
        let (f, config) = fixture(mode);
        let outside = f.0.join("external.txt");
        std::fs::write(&outside, "original").unwrap();
        let host = ToolHost::new(&config);
        assert!(host.call("portal_file_read", json!({"path":outside})).await.is_err());
        let edit = json!({"path":outside,"old_text":"original","new_text":"edited", "approved":true});
        assert!(host.call("portal_file_edit", edit.clone()).await.is_err());
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "original");
        let approver = Arc::new(Approver(Mutex::new(vec![]), true));
        let approved = ToolHost::new(&config).with_client_handler(approver.clone());
        approved.call("portal_file_edit", edit).await.unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "edited");
        let request = approver.0.lock().unwrap()[0].clone();
        assert_eq!(request["isolation"], "file-scope");
        assert_eq!(request["target"], serde_json::to_value(outside.canonicalize().unwrap()).unwrap());
        assert!(host.call("portal_file_write", json!({"path":outside,"content":"no grant carried over"})).await.is_err());
        approved.call("portal_file_write", json!({"path":outside,"content":"second grant"})).await.unwrap();
        assert_eq!(approver.0.lock().unwrap().len(), 2);
        let nested = f.0.join("new-directory/file.txt");
        assert!(host.call("portal_file_write", json!({"path":nested,"content":"denied"})).await.is_err());
        assert!(!nested.parent().unwrap().exists(), "Denied requests cannot create parents");
        approved.call("portal_file_write", json!({"path":nested,"content":"allowed"})).await.unwrap();
        assert_eq!(std::fs::read_to_string(nested).unwrap(), "allowed");
    }
}

#[tokio::test]
async fn full_access_applies_to_all_file_tools_without_workspace_boundary() {
    let (f, config) = fixture(PermissionMode::FullAccess);
    let host = ToolHost::new(&config);
    let outside = f.0.join("other/note.txt");
    host.call("portal_file_write", json!({"path":outside,"content":"marker"})).await.unwrap();
    host.call("portal_file_edit", json!({"path":outside,"old_text":"marker","new_text":"edited marker"})).await.unwrap();
    assert!(host.call("portal_file_read", json!({"path":outside})).await.unwrap().to_string().contains("edited marker"));
    assert!(host.call("portal_file_list", json!({"path":outside.parent()})).await.unwrap().to_string().contains("note.txt"));
    assert!(host.call("portal_search", json!({"path":outside.parent(),"pattern":"marker"})).await.unwrap().to_string().contains("edited marker"));
}

#[tokio::test]
async fn secrets_ask_and_broad_search_cannot_disclose_secrets_or_hardlinks() {
    let (f, config) = fixture(PermissionMode::Supervised);
    let root = &config.security.workspace_root;
    std::fs::write(root.join(".env"), "SECRET_MARKER").unwrap();
    std::fs::write(f.0.join("private.txt"), "HARDLINK_MARKER").unwrap();
    std::fs::hard_link(f.0.join("private.txt"), root.join("alias.txt")).unwrap();
    std::fs::write(root.join("normal.txt"), "NORMAL_MARKER").unwrap();
    let host = ToolHost::new(&config);
    assert!(host.call("portal_file_read", json!({"path":".env"})).await.is_err());
    assert!(host.call("portal_file_read", json!({"path":"alias.txt"})).await.is_err());
    let result = host.call("portal_search", json!({"pattern":"MARKER","include_ignored":true})).await.unwrap().to_string();
    assert!(result.contains("NORMAL_MARKER"));
    assert!(!result.contains("SECRET_MARKER") && !result.contains("HARDLINK_MARKER"));
    let approver = Arc::new(Approver(Mutex::new(vec![]), true));
    let approved = ToolHost::new(&config).with_client_handler(approver.clone());
    assert!(approved.call("portal_file_read", json!({"path":".env"})).await.unwrap().to_string().contains("SECRET_MARKER"));
    assert!(approved.call("portal_search", json!({"path":".env","pattern":"MARKER"})).await.unwrap().to_string().contains("SECRET_MARKER"));
    assert_eq!(approver.0.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn secret_reads_edits_and_writes_share_the_same_approval_boundary() {
    for mode in [PermissionMode::Supervised] {
        let (_f, config) = fixture(mode);
        let denied = ToolHost::new(&config);
        let approver = Arc::new(Approver(Mutex::new(vec![]), true));
        let approved = ToolHost::new(&config).with_client_handler(approver.clone());
        for path in [".aws/credentials", ".azure/accessTokens.json", ".gnupg/private.key", "auth.json", ".ENV.local"] {
            let target = config.security.workspace_root.join(path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(&target, "DUMMY_CREDENTIAL").unwrap();
            for (tool, args) in [
                ("portal_file_read", json!({"path":path})),
                ("portal_file_edit", json!({"path":path,"old_text":"DUMMY_","new_text":"DUMMY_"})),
                ("portal_file_write", json!({"path":path,"content":"changed"})),
            ] {
                assert!(denied.call(tool, args.clone()).await.is_err(), "{tool}: {path}");
                assert_eq!(std::fs::read_to_string(&target).unwrap(), "DUMMY_CREDENTIAL");
                let before = approver.0.lock().unwrap().len();
                approved.call(tool, args).await.unwrap();
                assert_eq!(approver.0.lock().unwrap().len(), before + 1);
            }
        }
    }
}

#[tokio::test]
async fn protected_configuration_requires_explicit_approval_and_disabled_tools_stay_disabled() {
    let (_f, mut config) = fixture(PermissionMode::Supervised);
    let approver = Arc::new(Approver(Mutex::new(vec![]), true));
    ToolHost::new(&config).with_client_handler(approver.clone())
        .call("portal_file_write", json!({"path":"tools/mcp.toml","content":"# approved"})).await.unwrap();
    assert_eq!(approver.0.lock().unwrap().len(), 1);
    config.tools.file = false;
    let host = ToolHost::new(&config).with_client_handler(approver.clone());
    assert!(host.call("portal_file_write", json!({"path":"notes.txt","content":"no"})).await.is_err());
    assert_eq!(approver.0.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn restricted_startup_never_loads_workspace_mcp() {
    for mode in [PermissionMode::ReadOnly, PermissionMode::Supervised] {
        let (_f, config) = fixture(mode);
        std::fs::create_dir_all(config.security.workspace_root.join("tools")).unwrap();
        // Invalid config proves the restricted startup never even attempts discovery.
        std::fs::write(config.security.workspace_root.join("tools/mcp.toml"), "invalid toml = [").unwrap();
        let host = ToolHost::new(&config);
        assert_eq!(host.load_custom_tools().await.unwrap(), 0);
        assert!(host.call("portal_tools_reload", json!({})).await.is_err());
    }
}

#[test]
fn shell_escalation_is_rejected_including_foreground_commands() {
    let (_f, config) = fixture(PermissionMode::Supervised);
    assert_eq!(plan(&config, "portal_exec", &json!({"command":"echo ordinary"}), true).unwrap().decision, Decision::Ask);
    assert_eq!(plan(&config, "portal_process", &json!({"action":"poll"}), true).unwrap().decision, Decision::Allow);
    assert_eq!(plan(&config, "portal_process", &json!({"action":"write"}), true).unwrap().decision, Decision::Ask);
    let args = json!({"command":"echo outside", "sandbox_permissions":"require_escalated", "justification":"needs host tools"});
    assert!(plan(&config, "portal_exec", &args, true).is_err());
    let mut background = args.clone(); background["background"] = json!(true);
    assert!(plan(&config, "portal_exec", &background, true).is_err());
    let mut no_reason = args; no_reason["justification"] = json!("");
    assert!(plan(&config, "portal_exec", &no_reason, true).is_err());
    assert!(plan(&config, "portal_exec", &json!({"command":"echo", "sandbox_permissions":"approve-me"}), true).is_err());
}

#[tokio::test]
async fn local_chat_binding_respects_explicit_read_rules_and_ambiguity() -> Result<()> {
    use crate::permissions::{Rule, Store};
    struct Local(Store, std::sync::atomic::AtomicUsize);
    impl ClientHandler for Local {
        fn permissions(&self) -> Option<&Store> { Some(&self.0) }
        fn is_desktop(&self) -> bool { true }
        fn handle_client_command<'a>(&'a self, verb: &'a str, _: &'a str, _: Option<&'a str>)
            -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
            Box::pin(async move {
                if verb == "security-approve" {
                    self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    return Ok("allow-once".into());
                }
                assert_eq!(verb, "chat-active", "already authorized directory asked again");
                Ok("active".into())
            })
        }
    }
    let (root, config) = fixture(PermissionMode::Supervised);
    let profile = root.0.join("profile");
    std::fs::create_dir(&profile)?;
    let handler = Arc::new(Local(Store::open(&profile.join("registration"), "a".repeat(64))?, Default::default()));
    let mut host = ToolHost::new(&config).with_client_handler(handler.clone());
    host.authenticated_relay = true;
    let store = &handler.0;
    let mut rule = store.inspect(&config.security.workspace_root)?;
    rule.rule = Some(Rule::Read);
    let revision = store.save(0, &[rule.clone()])?;
    let first = store.chats.begin("scene".into(), "first".into())?;
    let list = |rpc| host.call_from_rpc("portal_file_list", json!({"path":"."}), Some("scene"), &Value::Null, rpc);
    list(1).await?;
    list(5).await?;
    assert_eq!(handler.1.load(std::sync::atomic::Ordering::SeqCst), 1);
    let other = store.chats.begin("scene".into(), "other".into())?;
    assert!(list(2).await.is_err());
    store.chats.end(&other);
    rule.rule = Some(Rule::Deny);
    store.save(revision, &[rule])?;
    assert!(list(3).await.is_err());
    store.chats.end(&first);
    assert!(list(4).await.is_err());
    Ok(())
}

#[tokio::test]
async fn chat_refusal_is_shared_by_queued_calls_and_retries_but_not_new_submissions() -> Result<()> {
    use crate::permissions::Store;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Reviewer {
        store: Store,
        prompts: AtomicUsize,
    }
    impl ClientHandler for Reviewer {
        fn permissions(&self) -> Option<&Store> { Some(&self.store) }
        fn is_desktop(&self) -> bool { true }
        fn handle_client_command<'a>(&'a self, verb: &'a str, args: &'a str, _: Option<&'a str>)
            -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
            Box::pin(async move {
                if verb == "security-approve" && args.contains("verifySource") { return Ok("allow-once".into()); }
                assert_eq!(verb, "capability");
                let call: Value = serde_json::from_str(args)?;
                assert_eq!(call["capability"], "work");
                if call["operation"] == "goal" { return Ok("group documentation".into()); }
                self.prompts.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
                anyhow::bail!("{}",json!({"error":"approval_denied"}))
            })
        }
    }
    let (root, config) = fixture(PermissionMode::Supervised);
    let reviewer = Arc::new(Reviewer {
        store: Store::open(&root.0.join("registration"), "a".repeat(64))?,
        prompts: AtomicUsize::new(0),
    });
    let mut host = ToolHost::new(&config).with_client_handler(reviewer.clone());
    host.authenticated_relay = true;
    let chats = &reviewer.store.chats;
    let id = chats.begin("scene".into(), "review".into())?;
    let doc = host.call_from_rpc("portal_work", json!({"operation":"goal"}), Some("scene"), &Value::Null, 0).await?;
    assert_eq!(doc["content"][0]["text"], "group documentation");
    assert_eq!(reviewer.prompts.load(Ordering::SeqCst), 0);
    let manual = |rpc| host.call_from_rpc("portal_work", json!({"operation":"goal.list"}), Some("scene"), &Value::Null, rpc);
    let denied = |result: Result<Value>| { let error = result.unwrap_err().to_string(); assert!(error.contains("denied by user"), "{error}"); };
    let (a, b) = tokio::join!(manual(1), manual(2));
    denied(a);
    denied(b);
    assert_eq!(reviewer.prompts.load(Ordering::SeqCst), 1);
    let meta = json!({"portal_submission":id, "portal_step":"another-step"});
    assert!(host.call_from_rpc("portal_client", json!({"capability":"work","operation":"goal.list"}), Some("scene"), &meta, 8).await.unwrap_err().to_string().contains("Use portal_work"));
    denied(host.call_from_rpc("portal_work", json!({"operation":"goal.list"}), Some("scene"), &meta, 3).await);
    assert_eq!(reviewer.prompts.load(Ordering::SeqCst), 1);
    for (rpc, target) in [(4, "one"), (5, "two"), (6, "one")] {
        denied(host.call_from_rpc("portal_work", json!({"operation":"goal.get","id":target}), Some("scene"), &meta, rpc).await);
    }
    assert_eq!(reviewer.prompts.load(Ordering::SeqCst), 3);
    chats.end(&id);
    chats.begin("scene".into(), "review".into())?;
    denied(manual(7).await);
    assert_eq!(reviewer.prompts.load(Ordering::SeqCst), 4);
    Ok(())
}

mod task_reads {
    use crate::permissions::{operations::Operation, DeviceChange, SiteRule, Store};
    use crate::tools::security::task_read_limit;
    use anyhow::Result;
    use serde_json::json;

    #[tokio::test]
    async fn website_decisions_survive_unrelated_edits_but_not_removal() -> Result<()> {
        use super::{Arc, ClientHandler, Future, Pin};
        use crate::permissions::Capability;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Reviewer(Store, AtomicUsize, bool);
        impl ClientHandler for Reviewer {
            fn permissions(&self) -> Option<&Store> { Some(&self.0) }
            fn handle_client_command<'a>(&'a self, verb: &'a str, _: &'a str, _: Option<&'a str>)
                -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
                Box::pin(async move {
                    assert_eq!(verb, "security-approve");
                    self.1.fetch_add(1, Ordering::Relaxed);
                    Ok(if self.2 { "allow-task" } else { "deny" }.into())
                })
            }
        }
        for allowed in [true, false] {
            let root = crate::kits::tests::TestKits::new();
            let store = Store::open(&root.0.join("registration"), "a".repeat(64))?;
            let reviewer = Arc::new(Reviewer(store, 0.into(), allowed));
            let (_fixture, config) = super::fixture(super::PermissionMode::Supervised);
            let mut host = super::ToolHost::new(&config).with_client_handler(reviewer.clone());
            let store = &reviewer.0;
            let id = store.chats.begin("scene".into(), "read".into())?;
            let meta = json!({"portal_submission":id, "portal_step":"read"});
            host.chat = Some(store.chats.bind(Some("scene"), &meta, 1)?);
            let origin = "https://docs.example";
            let site = |origin: &str| DeviceChange::Site {
                original: None, origin: origin.into(), rule: SiteRule::Ask,
            };
            store.change_device(0, site(origin))?;
            let first = json!("https://docs.example/a");
            let next = json!({"urls":["https://docs.example/b"]});
            assert_eq!(host.review_public_read(&first, Some("scene")).await.is_ok(), allowed);
            store.change_device(1, DeviceChange::Switch { capability: Capability::Camera, enabled: true })?;
            store.change_device(2, site("https://other.example"))?;
            assert_eq!(host.review_public_read(&next, Some("scene")).await.is_ok(), allowed);
            assert_eq!(reviewer.1.load(Ordering::Relaxed), 1);
            store.change_device(3, DeviceChange::Remove { origin: origin.into() })?;
            store.change_device(4, site(origin))?;
            assert_eq!(host.review_public_read(&next, Some("scene")).await.is_ok(), allowed);
            assert_eq!(reviewer.1.load(Ordering::Relaxed), 2);
        }
        Ok(())
    }

    #[tokio::test]
    async fn web_reads_share_only_the_reviewed_range_in_the_active_submission() -> Result<()> {
        let root = crate::kits::tests::TestKits::new();
        let store = Store::open(&root.0.join("registration"), "a".repeat(64))?;
        let id = store.chats.begin("scene".into(), "check".into())?;
        let meta = json!({"portal_submission":id, "portal_step":"read"});
        let chat = store.chats.bind(Some("scene"), &meta, 1)?;
        let scope = |url: &str, limit: u64| -> Result<Operation<'_>> {
            let mut args = json!({"url":url,"max_chars":limit.to_string()});
            let limit = task_read_limit("portal_web_fetch", &mut args)?.unwrap();
            assert_eq!(args["max_chars"], limit);
            Operation::new(&store, Some(&chat), &chat.access.operations, "scene", &root.0, ("portal_web_fetch", (), &args["url"]), Some(limit))
        };
        let url = "https://docs.example/guide?part=one";
        let read = scope(url, 4096)?;
        let unexpected = || async { panic!("unexpected approval") };
        let (first, second) = tokio::join!(
            read.review(false, async {
                tokio::task::yield_now().await;
                store.change_access_mode(0, true).await?;
                store.change_access_mode(1, false).await?;
                Ok("allow-task".into())
            }),
            read.review(false, unexpected())
        );
        assert_eq!(first?, "allow-once");
        assert_eq!(second?, "allow-once");
        assert_eq!(scope(url, 123)?.review(false, unexpected()).await?, "allow-once");
        let deny = || async { Ok("deny".into()) };
        assert_eq!(scope(url, 8192)?.review(false, deny()).await?, "deny");
        assert_eq!(scope(url, 5000)?.review(false, unexpected()).await?, "deny");
        assert_eq!(read.review(false, unexpected()).await?, "allow-once");
        for other in [
            "https://docs.example/guide?part=two",
            "https://docs.example/index",
            "https://another.example/guide",
        ] {
            assert_eq!(scope(other, 100)?.review(false, deny()).await?, "deny");
        }
        store.change_device(0, DeviceChange::Site {
            original: None, origin: "https://unrelated.example".into(), rule: SiteRule::Ask,
        })?;
        read.check()?;
        assert_eq!(scope(url, 123)?.review(false, unexpected()).await?, "allow-once");
        assert_eq!(scope(url, 5000)?.review(false, unexpected()).await?, "deny");
        store.change_device(
            1,
            DeviceChange::Site {
                original: None,
                origin: "https://docs.example".into(),
                rule: SiteRule::Ask,
            },
        )?;
        assert!(read.check().is_err());
        let revised = scope(url, 123)?;
        assert_eq!(
            revised.review(false, async { Ok("allow-once".into()) }).await?,
            "allow-once"
        );
        assert_eq!(revised.review(false, deny()).await?, "deny");
        let pending = scope("https://public.example/", 50)?;
        assert!(pending
            .review(false, async {
                store.chats.end(&id);
                Ok("allow-task".into())
            })
            .await
            .is_err());
        assert!(revised.review(false, unexpected()).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn exact_access_shares_only_the_task_and_persists_only_on_explicit_choice() -> Result<()> {
        use crate::tools::exec::TaskAccess;
        let root = crate::kits::tests::TestKits::new();
        let profile = root.0.join("registration");
        let open = |subject: &str| Store::open(&profile, subject.repeat(64));
        let store = open("a")?;
        let parent = TaskAccess::default();
        let delegate = parent.delegated();
        let next = TaskAccess::default();
        let unexpected = || async { panic!("unexpected prompt") };
        let allow = || async { Ok("allow-task".into()) };
        let scope = |scene: &str, version: u32, value: &str| Operation::new(
            &store, None, &next.operations, scene, &root.0, ("tool", version, &json!(value)), None,
        );
        let initial = Operation::new(&store, None, &parent.operations, "scene", &root.0, ("tool", 1, &json!("input")), None)?;
        let child = Operation::new(&store, None, &delegate.operations, "scene", &root.0, ("tool", 1, &json!("input")), None)?;
        let (a,b) = tokio::join!(initial.review(false,allow()),child.review(false,unexpected()));
        assert_eq!(a?, "allow-once");
        assert_eq!(b?, "allow-once");
        assert_eq!(scope("scene",1,"input")?.review(false,async { Ok("allow-always".into()) }).await?, "allow-once");
        for other in [scope("elsewhere",2,"input")?,scope("scene",2,"input")?,scope("scene",1,"changed")?] {
            assert_eq!(other.review(false,async { Ok("deny".into()) }).await?, "deny");
            assert_eq!(other.review(false,unexpected()).await?, "deny");
        }
        drop(store);
        for (subject,scene,expected) in [("a","scene",true),("b","scene",false),("a","other",false)] {
            let store = open(subject)?;
            let task = TaskAccess::default();
            let read = Operation::new(&store,None,&task.operations,scene,&root.0,("tool", 1, &json!("input")),None)?;
            let answer = read.review(false,async { Ok("deny".into()) }).await?;
            assert_eq!(answer == "allow-once",expected);
            if expected {
                assert_eq!(read.review(true,async { Ok("deny".into()) }).await?, "deny");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn web_grant_revocation_invalidates_inflight_review_without_storing_the_url() -> Result<()> {
        let root = crate::kits::tests::TestKits::new();
        let store = Store::open(&root.0.join("registration"), "a".repeat(64))?;
        let task = crate::tools::exec::TaskAccess::default();
        let web = |limit| Operation::new(
            &store, None, &task.operations, "scene", &root.0,
            ("portal_web_fetch", (), &json!("https://docs.example/private?value=hidden")), Some(limit),
        );
        web(100)?.review(false, async { Ok(json!({"always":"Reference guide"}).to_string()) }).await?;
        let listed = store.saved_grants()?;
        let grant = &listed["operations"][0];
        assert_eq!(grant["origin"], "https://docs.example");
        assert_eq!(grant["label"], "Reference guide");
        assert_eq!(grant["limit"], 100);
        assert!(!listed.to_string().contains("private"));
        let result = web(200)?.review(false, async {
            store.change_grant(grant["id"].as_str().unwrap(), store.current_revision()?, None)?;
            Ok("allow-always".into())
        }).await;
        assert!(result.is_err());
        assert_eq!(store.saved_grants()?["operations"], json!([]));
        assert_eq!(web(100)?.review(false, async { Ok("deny".into()) }).await?, "deny");
        Ok(())
    }

    #[tokio::test]
    async fn saved_operations_are_individually_revocable() -> Result<()> {
        use crate::tools::exec::TaskAccess;
        let root = crate::kits::tests::TestKits::new();
        let path = root.0.join("registration");
        let open = || Store::open(&path, "a".repeat(64));
        let store = open()?;
        let task = TaskAccess::default();
        let op = |input: &str| Operation::new(&store, None, &task.operations, "scene", &root.0, ("tool", (), &json!(input)), None);
        for input in ["private-one","private-two"] {
            op(input)?.review(false, async { Ok("allow-always".into()) }).await?;
        }
        let listed = store.saved_grants()?;
        let grants = listed["operations"].as_array().expect("missing operation grants");
        assert_eq!(grants.len(), 2);
        assert!(!listed.to_string().contains("private-"));
        assert_ne!(grants[0]["label"], grants[1]["label"], "no visible scope distinction");
        let id = grants[0]["id"].as_str().unwrap();
        let first = op("private-one")?;
        first.review(false, async { panic!("already authorized") }).await?;
        let other = op("private-two")?;
        store.change_grant(id, listed["revision"].as_i64().unwrap(), None)?;
        assert!(first.check().is_err());
        other.check()?;
        let deny = || async { Ok("deny".into()) };
        assert_eq!(op("private-one")?.review(false, deny()).await?, "deny");
        assert_eq!(op("private-two")?.review(false, deny()).await?, "allow-once");
        drop(store);
        let reopened = open()?;
        assert_eq!(reopened.saved_grants()?["operations"].as_array().unwrap().len(), 1);
        Ok(())
    }

    #[test]
    fn only_typed_single_record_reads_and_public_fetches_qualify() {
        for (tool, mut args) in [
            ("portal_exec", json!({"command":"@work goal record"})),
            (
                "portal_client",
                json!({"capability":"scene","operation":"task.get","id":"row"}),
            ),
            (
                "portal_work",
                json!({"operation":"task.get","id":"row","input":{}}),
            ),
            ("portal_work", json!({"operation":"task.get","id":"--help"})),
            ("portal_work", json!({"operation":"task.detail","id":"row"})),
            ("portal_work", json!({"operation":"task.create","id":"row"})),
            (
                "portal_web_fetch",
                json!({"url":"https://docs.example","approved":true}),
            ),
            ("custom_reader", json!({"read_only":true})),
            ("portal_camera", json!({"source":"camera"})),
        ] {
            assert_eq!(task_read_limit(tool, &mut args).unwrap(), None);
        }
        assert!(
            task_read_limit("portal_web_fetch", &mut json!({"url":"file:///private"})).is_err()
        );
        let mut args = json!({"capability":"work","operation":"task.get","id":"work_abc"});
        assert_eq!(
            task_read_limit("portal_client", &mut args).unwrap(),
            Some(1)
        );
    }
}

struct ModeDesktop(crate::permissions::Store);
impl ClientHandler for ModeDesktop {
    fn permissions(&self) -> Option<&crate::permissions::Store> { Some(&self.0) }
    fn is_desktop(&self) -> bool { true }
    fn handle_client_command<'a>(&'a self, verb: &'a str, _: &'a str, _: Option<&'a str>)
        -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
        Box::pin(async move {
            Ok(match verb {
                "chat-active" => "active",
                "sandbox-review" => "allow-once",
                "security-approve" => "deny",
                _ => anyhow::bail!("Unexpected request {verb}"),
            }.into())
        })
    }
}

fn managed_mode_host() -> Result<(Fixture,ToolHost,Arc<ModeDesktop>,Value)> {
    let (root, mut config) = fixture(PermissionMode::Supervised);
    config.tools.exec = true;
    let profile = root.0.join("profile");
    std::fs::create_dir(&profile)?;
    let handler = Arc::new(ModeDesktop(crate::permissions::Store::open(
        &profile.join("registration"), "e".repeat(64))?));
    let mut host = ToolHost::new(&config).with_client_handler(handler.clone());
    host.authenticated_relay = true;
    let id = handler.0.chats.begin("scene".into(),"inspect project".into())?;
    Ok((root,host,handler,json!({"portal_submission":id,"portal_step":"step"})))
}

#[tokio::test]
async fn exact_file_consent_tracks_access_level_and_file_identity() -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct Desktop(crate::permissions::Store, Mutex<Vec<Value>>, AtomicBool);
    impl ClientHandler for Desktop {
        fn permissions(&self) -> Option<&crate::permissions::Store> { Some(&self.0) }
        fn is_desktop(&self) -> bool { true }
        fn handle_client_command<'a>(&'a self, verb: &'a str, args: &'a str, _: Option<&'a str>)
            -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
            Box::pin(async move {
                match verb {
                    "chat-active" => Ok("active".into()),
                    "sandbox-project" => Ok(String::new()),
                    "security-approve" => {
                        let request: Value = serde_json::from_str(args)?;
                        self.1.lock().unwrap().push(request["fileAccess"].clone());
                        Ok(if self.2.load(Ordering::Relaxed) { "deny" } else { "allow-once" }.into())
                    }
                    _ => anyhow::bail!("Unexpected request {verb}"),
                }
            })
        }
    }
    let (root, config) = fixture(PermissionMode::Supervised);
    let profile = root.0.join("profile");
    std::fs::create_dir(&profile)?;
    let desktop = Arc::new(Desktop(crate::permissions::Store::open(
        &profile.join("registration"), "d".repeat(64))?, Mutex::default(), AtomicBool::new(false)));
    let mut host = ToolHost::new(&config).with_client_handler(desktop.clone());
    host.authenticated_relay = true;
    let id = desktop.0.chats.begin("room".into(), "update a note".into())?;
    let meta = json!({"portal_submission":id,"portal_step":"note"});
    let path = root.0.join("note.md");
    std::fs::write(&path, "original")?;
    let read = |rpc| host.call_from_rpc("portal_file_read", json!({"path":path}), Some("room"), &meta, rpc);
    let append = |rpc| host.call_from_rpc("portal_file_write",
        json!({"path":path,"append":true,"content":"!"}), Some("room"), &meta, rpc);
    read(1).await?;
    read(2).await?;
    append(3).await?;
    append(4).await?;
    assert!(read(5).await?.to_string().contains("original!!"));
    std::fs::rename(&path, root.0.join("previous.md"))?;
    std::fs::write(&path, "replacement")?;
    read(6).await?;
    assert_eq!(*desktop.1.lock().unwrap(), [json!("read"), json!("edit"), json!("read")]);
    desktop.2.store(true, Ordering::Relaxed);
    let write = |rpc, content| host.call_from_rpc("portal_file_write",
        json!({"path":path,"append":true,"content":content}), Some("room"), &meta, rpc);
    let (a,b) = tokio::join!(write(7, "a"), write(8, "b"));
    assert!(a.is_err() && b.is_err());
    assert_eq!(desktop.1.lock().unwrap().len(), 4, "same rejected file edit");
    assert_eq!(std::fs::read_to_string(&path)?, "replacement");
    std::fs::rename(&path, root.0.join("previous-again.md"))?;
    std::fs::write(&path, "new")?;
    for offset in [0, 1] {
        assert!(host.call_from_rpc("portal_file_read", json!({"path":path,"offset":offset}),
            Some("room"), &meta, 9 + offset).await.is_err());
    }
    assert_eq!(desktop.1.lock().unwrap().len(), 5, "one read review on replacement");
    Ok(())
}

#[cfg(any(windows, target_os = "macos"))]
#[tokio::test]
async fn directory_review_is_the_request_decision_for_parallel_chat_steps() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Desktop(crate::permissions::Store, AtomicUsize);
    impl ClientHandler for Desktop {
        fn permissions(&self) -> Option<&crate::permissions::Store> { Some(&self.0) }
        fn is_desktop(&self) -> bool { true }
        fn handle_client_command<'a>(&'a self, verb: &'a str, args: &'a str, _: Option<&'a str>)
            -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
            Box::pin(async move {
                if verb == "chat-active" { return Ok("active".into()); }
                assert_eq!(verb, "sandbox-review");
                let request: Value = serde_json::from_str(args)?;
                assert_eq!(request["chatSource"]["confirmRequest"], true);
                assert_eq!(request["chatSource"]["summary"], "inspect files");
                assert!(request["sandbox"]["root"].is_string());
                let first = self.1.fetch_add(1, Ordering::SeqCst) == 0;
                tokio::task::yield_now().await;
                Ok(if first { "allow-once" } else { "deny" }.into())
            })
        }
    }
    let (root, config) = fixture(PermissionMode::Supervised);
    let profile = root.0.join("profile");
    std::fs::create_dir(&profile)?;
    let desktop = Arc::new(Desktop(crate::permissions::Store::open(
        &profile.join("registration"), "b".repeat(64))?, AtomicUsize::new(0)));
    let mut host = ToolHost::new(&config).with_client_handler(desktop.clone());
    host.authenticated_relay = true;
    let chats = &desktop.0.chats;
    let begin = || chats.begin("room".into(), "inspect files".into());
    let id = begin()?;
    std::fs::write(config.security.workspace_root.join("input.txt"), "contents")?;
    let list = |rpc| host.call_from_rpc("portal_file_list", json!({"path":"."}), Some("room"), &Value::Null, rpc);
    let read = |rpc| host.call_from_rpc("portal_file_read", json!({"path":"input.txt"}), Some("room"), &Value::Null, rpc);
    let (a, b) = tokio::join!(read(1), list(2));
    assert!(a?.to_string().contains("contents"));
    b?;
    assert_eq!(desktop.1.load(Ordering::SeqCst), 1);
    let next = begin()?;
    assert!(list(3).await.is_err());
    chats.end(&id);
    let (a, b) = tokio::join!(list(4), read(5));
    assert!(a.is_err() && b.is_err());
    assert_eq!(desktop.1.load(Ordering::SeqCst), 2);
    chats.end(&next);
    Ok(())
}

#[tokio::test]
async fn project_scope_guidance_reaches_main_discovery_and_execution() -> Result<()> {
    let (_root, host, _, _) = managed_mode_host()?;
    let tools = host.list_tools().await;
    for name in ["portal_search", "portal_file_list", "portal_exec"] {
        let tool = tools.iter().find(|tool| tool.name == name).unwrap();
        assert!(tool.description.contains(crate::tools::PROJECT_SCOPE_HINT), "{name}");
    }
    Ok(())
}

#[tokio::test]
async fn review_source_precedes_saved_read_work_and_dispatch() -> Result<()> {
    for (tool,args) in [
        ("portal_file_list", json!({"path":"."})),
        ("portal_work", json!({"operation":"goal.list"})),
        ("portal_subagent_spawn", json!({"task":"do not dispatch"})),
    ] {
        let (root,host,handler,_) = managed_mode_host()?;
        let mut entry = handler.0.inspect(&root.0.join("workspace"))?;
        entry.rule = Some(crate::permissions::Rule::Read);
        handler.0.save(0,&[entry])?;
        let result=host.call_from_rpc(tool,args,Some("scene"),&Value::Null,1).await;
        assert!(result.unwrap_err().to_string().contains("Chat source not confirmed"), "{tool}");
    }
    Ok(())
}

#[tokio::test]
async fn mode_missing_chat_binding_needs_personal_review() -> Result<()> {
    let (root,host,handler,meta) = managed_mode_host()?;
    handler.0.change_access_mode(0,true).await?;
    let file = root.0.join("sample");
    std::fs::write(&file,"data")?;
    let args = json!({"path":file});
    host.call_from_rpc("portal_file_read",args.clone(),Some("scene"),&meta,1).await?;
    assert!(host.call_from_rpc("portal_file_read",args,Some("scene"),&Value::Null,2).await.is_err());
    Ok(())
}

#[tokio::test]
async fn mode_status_follows_actual_execution_and_switch() -> Result<()> {
    let (_root,host,handler,meta) = managed_mode_host()?;
    for (n,full,enabled) in [(1,false,true),(2,true,true),(3,true,false),(4,false,true)] {
        let mode = handler.0.access_mode();
        handler.0.change_access_mode(mode.revision,full).await?;
        host.set_commands(enabled);
        let reply = host.call_from_rpc("portal_status",json!({}),Some("scene"),&meta,n).await?;
        let status: Value = serde_json::from_str(reply["content"][0]["text"].as_str().unwrap())?;
        let auth = &status["authorization"];
        assert_eq!(status["capabilities"]["kit_isolation"]["exec_can_manage_host"], full && enabled);
        assert_eq!(auth["permission_mode"], if full {"FullAccess"} else {"Supervised"});
        if enabled && !full {
            assert_eq!(auth["command_network"], "offline");
            assert_eq!(auth["approval_scope"], "resource-and-task");
        }
        assert_eq!(auth["subagent_tools"], "same-as-desktop-for-built-in-tasks");
        if !enabled { assert_eq!(auth["command_backend"],"disabled"); }
        else { assert_eq!(auth["command_backend"]=="host",full); }
    }
    Ok(())
}

#[cfg(any(windows,target_os="macos"))]
#[tokio::test]
async fn mode_standard_sandbox_honors_child_denial_on_restore() -> Result<()> {
    let (root,host,handler,meta) = managed_mode_host()?;
    let child = root.0.join("workspace").join("restricted");
    std::fs::create_dir(&child)?;
    let mut entry = handler.0.inspect(&child)?;
    entry.rule = Some(crate::permissions::Rule::DenyEdit);
    handler.0.save(0,&[entry])?;
    handler.0.change_access_mode(0,true).await?;
    handler.0.change_access_mode(1,false).await?;
    let reply = host.call_from_rpc("portal_exec",json!({"command":"echo test > restricted/marker"}),Some("scene"),&meta,1).await;
    assert!(!child.join("marker").exists(),"{reply:?}");
    assert!(reply.is_err() || reply?["isError"]==true);
    Ok(())
}

#[tokio::test]
async fn review_running_search_never_returns_data_after_restore() -> Result<()> {
    let (root,host,handler,meta) = managed_mode_host()?;
    handler.0.change_access_mode(0,true).await?;
    let directory = root.0.join("search");
    std::fs::create_dir(&directory)?;
    for n in 0..64 {
        std::fs::write(directory.join(n.to_string()), "x".repeat(65536) + "protected-result")?;
    }
    let search = host.call_from_rpc("portal_search",json!({"path":directory,"pattern":"protected-result"}),
        Some("scene"),&meta,1);
    tokio::pin!(search);
    tokio::select! {
        biased;
        reply = &mut search => panic!("expected pending search, got {reply:?}"),
        _ = tokio::task::yield_now() => {}
    }
    handler.0.change_access_mode(1,false).await?;
    let error = search.await.unwrap_err().to_string();
    assert!(error.contains("during read"),"{error}");
    Ok(())
}

#[tokio::test]
async fn background_session_belongs_to_the_launching_task() -> Result<()> {
    let (_root, host, handler, meta) = managed_mode_host()?;
    handler.0.change_access_mode(0, true).await?;
    let command = if cfg!(windows) { json!({"shell":"powershell","command":"Start-Sleep -Seconds 20","background":true}) }
        else { json!({"command":"sleep 20","background":true}) };
    let launched = host.call_from_rpc("portal_exec", command, Some("scene"), &meta, 1).await?;
    let info: Value = serde_json::from_str(launched["content"][0]["text"].as_str().unwrap())?;
    let session = &info["session_id"];
    assert!(session.is_string());
    for scene in ["scene", "other"] {
        let id = handler.0.chats.begin(scene.into(), "independent".into())?;
        let foreign = json!({"portal_submission":id, "portal_step":"step"});
        let list = host.call_from_rpc("portal_process",json!({"action":"list"}),Some(scene),&foreign,2).await?;
        assert!(!list.to_string().contains(session.as_str().unwrap()));
        for (n,action) in ["log", "poll", "write", "kill"].into_iter().enumerate() {
            let args = json!({"action":action,"session_id":session,"data":"test"});
            let result = host.call_from_rpc("portal_process", args, Some(scene), &foreign, n as u64 + 3).await;
            assert!(result.unwrap_err().to_string().contains("Unknown session"));
        }
    }
    host.set_commands(false);
    let args = json!({"action":"kill","session_id":session});
    let stopping = host.call_from_rpc("portal_process", args.clone(), Some("scene"), &meta, 9).await?;
    assert!(matches!(stopping["status"].as_str(), Some("unconfirmed" | "stopped")));
    let poll = json!({"action":"poll","session_id":session,"timeout_ms":5000});
    let reply = host.call_from_rpc("portal_process", poll, Some("scene"), &meta, 10).await?;
    let receipt: Value = serde_json::from_str(reply["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(receipt["status"]["kind"], "exited");
    let stopped = host.call_from_rpc("portal_process", args, Some("scene"), &meta, 11).await?;
    assert_eq!(stopped["status"],"stopped");
    Ok(())
}

async fn pipe_session(root: &Fixture, host: &ToolHost, handler: &ModeDesktop, meta: &Value)
    -> Result<crate::process_manager::SessionInfo> {
    let mut config = PortalConfig::default();
    config.security.permission_mode = PermissionMode::FullAccess;
    config.security.workspace_root = root.0.join("workspace");
    let sleep = if cfg!(windows) { "powershell -NoProfile -Command Start-Sleep -Seconds 10" } else { "sleep 10" };
    let pm = &host.process_manager;
    let revision = handler.0.current_revision()?;
    let mut lease = handler.0.sandbox_run(&config.security.workspace_root, revision, None)?;
    lease.submission = meta["portal_submission"].as_str().map(str::to_owned);
    let (_enabled, commands) = tokio::sync::watch::channel(true);
    let shell = crate::exec_policy::ExecShell::Default;
    let info = pm.spawn_with_shell(&config, sleep, config.security.workspace_root.to_str().unwrap(), &[],
        shell, crate::tools::text::OutputEncoding::Auto.for_shell(shell), Some("scene"), commands, Some(lease)).await?;
    Ok(info)
}

#[tokio::test]
async fn review_downgrade_interrupts_the_active_pipe_writer() -> Result<()> {
    let (root,host,handler,meta) = managed_mode_host()?;
    let pm = &host.process_manager;
    let info = pipe_session(&root, &host, &handler, &meta).await?;
    handler.0.change_access_mode(0,true).await?;
    let args = json!({"session_id":info.session_id,"action":"write","data":"x".repeat(crate::process_manager::MAX_STDIN_WRITE_BYTES)});
    let pending = host.call_from_rpc("portal_process",args,Some("scene"),&meta,1);
    tokio::pin!(pending);
    assert!(tokio::time::timeout(std::time::Duration::from_millis(100),&mut pending).await.is_err());
    handler.0.change_access_mode(1,false).await?;
    let result = tokio::time::timeout(std::time::Duration::from_secs(1),pending).await;
    pm.kill(&info.session_id).await?;
    assert!(matches!(result,Ok(Err(_))),"{result:?}");
    Ok(())
}

#[tokio::test]
async fn mode_downgrade_interrupts_queued_input_to_existing_session() -> Result<()> {
    let (root,host,handler,meta) = managed_mode_host()?;
    let pm = &host.process_manager;
    let info = pipe_session(&root, &host, &handler, &meta).await?;
    let data = vec![b'a'; 256*1024];
    let blocking = pm.write_stdin(&info.session_id,&data);
    tokio::pin!(blocking);
    assert!(tokio::time::timeout(std::time::Duration::from_millis(100),&mut blocking).await.is_err());
    handler.0.change_access_mode(0,true).await?;
    let args = json!({"session_id":info.session_id,"action":"write","data":"queued"});
    let pending = host.call_from_rpc("portal_process",args,Some("scene"),&meta,1);
    tokio::pin!(pending);
    assert!(tokio::time::timeout(std::time::Duration::from_millis(100),&mut pending).await.is_err());
    handler.0.change_access_mode(1,false).await?;
    let result = tokio::time::timeout(std::time::Duration::from_secs(1),pending).await;
    pm.kill(&info.session_id).await?;
    assert!(matches!(result,Ok(Err(_))),"{result:?}");
    Ok(())
}

#[tokio::test]
async fn access_mode_switch_preserves_pending_chat_operation_without_approving_business_actions() -> Result<()> {
    use crate::permissions::Store;
    struct Desktop {
        store: Store,
        opened: tokio::sync::Notify,
        answer: tokio::sync::Notify,
    }
    impl ClientHandler for Desktop {
        fn permissions(&self) -> Option<&Store> { Some(&self.store) }
        fn is_desktop(&self) -> bool { true }
        fn handle_client_command<'a>(&'a self, verb: &'a str, args: &'a str, _: Option<&'a str>)
            -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
            Box::pin(async move {
                match verb {
                    "chat-active" => Ok("active".into()),
                    "sandbox-review" | "security-approve" => {
                        let value: Value = serde_json::from_str(args)?;
                        if value["confirmReplacement"] == true || value["tool"] == "portal_web_fetch" {
                            return Ok("deny".into());
                        }
                        anyhow::ensure!(!self.store.access_mode().full, "Duplicate approval");
                        self.opened.notify_one();
                        self.answer.notified().await;
                        Ok("deny".into())
                    }
                    _ => anyhow::bail!("Unexpected desktop operation: {verb}"),
                }
            })
        }
    }
    let (root, mut config) = fixture(PermissionMode::Supervised);
    config.tools.exec = true;
    let profile = root.0.join("profile");
    std::fs::create_dir(&profile)?;
    let handler = Arc::new(Desktop {
        store: Store::open(&profile.join("registration"), "d".repeat(64))?,
        opened: Default::default(),
        answer: Default::default(),
    });
    let mut host = ToolHost::new(&config).with_client_handler(handler.clone());
    host.authenticated_relay = true;
    let store = &handler.store;
    let source = store.chats.begin("scene".into(), "build".into())?;
    let meta = json!({"portal_submission":source, "portal_step":"step"});
    let run = |name, args, id| host.call_from_rpc(name,args,Some("scene"),&meta,id);
    let (first, saved) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(run("portal_exec",json!({"command":"echo once >> result.txt"}),1), async {
            handler.opened.notified().await;
            let saved = store.change_access_mode(0,true).await;
            tokio::task::yield_now().await;
            handler.answer.notify_one();
            saved
        })
    }).await?;
    saved?;
    assert!(first.unwrap_err().to_string().contains("denied by user"));
    assert!(!config.security.workspace_root.join("result.txt").exists());
    let result = run("portal_exec",json!({"command":"echo once >> result.txt"}),9).await?;
    assert_ne!(result["isError"], true, "{result}");
    assert_eq!(std::fs::read_to_string(config.security.workspace_root.join("result.txt"))?.lines().count(),1);
    let external = root.0.join("external.txt");
    run("portal_file_write",json!({"path":external,"content":"original"}),2).await?;
    run("portal_file_read",json!({"path":external}),3).await?;
    run("portal_file_write",json!({"path":external,"content":"replacement"}),4).await?;
    run("portal_file_edit",json!({"path":external,"old_text":"replacement","new_text":"edited"}),7).await?;
    assert_eq!(std::fs::read_to_string(&external)?, "edited");
    let protected = root.0.join(".env");
    std::fs::write(&protected, "original")?;
    assert!(run("portal_file_write",json!({"path":protected,"content":"blocked"}),8).await.is_err());
    assert_eq!(std::fs::read_to_string(&protected)?, "original");
    assert!(run("portal_web_fetch",json!({"url":"https://example.invalid"}),5).await.is_err());
    host.set_commands(false);
    assert!(run("portal_exec",json!({"command":"echo not-allowed"}),6).await.is_err());
    assert!(store.saved_grants()?["grants"].as_array().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn access_mode_revocation_stops_foreground_and_background_host_commands() -> Result<()> {
    use crate::permissions::Store;
    let (root, mut config) = fixture(PermissionMode::FullAccess);
    config.tools.exec = true;
    let manager = ToolHost::new(&config).process_manager;
    let store = Store::open(&root.0.join("registration"), "b".repeat(64))?;
    let (enabled, _) = tokio::sync::watch::channel(true);
    #[cfg(windows)]
    let args = json!({"shell":"powershell","command":"$child = Start-Process -FilePath (Get-Process -Id $PID).Path -ArgumentList '-NoProfile -Command Start-Sleep -Seconds 30' -PassThru -WindowStyle Hidden; Set-Content -Encoding ASCII -LiteralPath pending -Value $child.Id; Move-Item -LiteralPath pending -Destination ready; Start-Sleep -Seconds 30"});
    #[cfg(not(windows))]
    let args = json!({"command":"echo yes > ready; sleep 30"});
    for background in [false, true] {
        let mode = store.access_mode();
        store.change_access_mode(mode.revision,true).await?;
        let guard = store.host_run(store.access_mode())?;
        let mut input = args.clone();
        input["background"] = json!(background);
        let ready = config.security.workspace_root.join("ready");
        let execution = crate::tools::exec::execute(&config, &manager, None, input, false, enabled.subscribe(), Some(guard));
        let revoke = async {
            for _ in 0..200 {
                if ready.exists() { break; }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            assert!(ready.exists());
            #[cfg(windows)]
            use std::os::windows::io::{OwnedHandle, FromRawHandle, AsRawHandle};
            #[cfg(windows)]
            use windows_sys::Win32::{Foundation::{WAIT_TIMEOUT, WAIT_OBJECT_0}, Storage::FileSystem::SYNCHRONIZE,
                System::Threading::{OpenProcess,WaitForSingleObject}};
            #[cfg(windows)]
            let child = {
                let pid = std::fs::read_to_string(&ready)?.trim().parse::<u32>()?;
                let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
                assert!(!handle.is_null());
                let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
                assert_eq!(unsafe { WaitForSingleObject(handle.as_raw_handle(),0) }, WAIT_TIMEOUT);
                handle
            };
            let changed = store.change_access_mode(store.access_mode().revision, false).await;
            #[cfg(windows)]
            assert_eq!(unsafe { WaitForSingleObject(child.as_raw_handle(),0) }, WAIT_OBJECT_0);
            changed
        };
        let (outcome, changed) = tokio::join!(execution, revoke);
        let changed = changed?;
        assert_eq!(changed["stopped"], 1);
        assert_eq!(changed["unconfirmed"], 0);
        assert_eq!(outcome.is_ok(), background, "{outcome:?}");
        std::fs::remove_file(ready)?;
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_changed_file_target_requires_another_decision_before_writing() {
    struct Redirect(PathBuf, Mutex<Vec<String>>);
    impl ClientHandler for Redirect {
        fn handle_client_command<'a>(&'a self, verb: &'a str, args: &'a str, _: Option<&'a str>)
            -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
            Box::pin(async move {
                assert_eq!(verb, "security-approve");
                let mut targets = self.1.lock().unwrap();
                let request: Value = serde_json::from_str(args)?;
                targets.push(request["target"].as_str().unwrap().to_owned());
                if targets.len() == 1 {
                    std::fs::remove_file(self.0.join("current"))?;
                    std::os::unix::fs::symlink(self.0.join("second"), self.0.join("current"))?;
                    return Ok("allow-once".into());
                }
                Ok("deny".into())
            })
        }
    }
    let (_fixture, config) = fixture(PermissionMode::Supervised);
    let root = config.security.workspace_root.canonicalize().unwrap();
    for name in ["first", "second"] { std::fs::create_dir(root.join(name)).unwrap(); }
    std::os::unix::fs::symlink(root.join("first"), root.join("current")).unwrap();
    let client = Arc::new(Redirect(root.clone(), Mutex::new(vec![])));
    let host = ToolHost::new(&config).with_client_handler(client.clone());
    let args = json!({"path":"current/report","content":"test"});
    let result = host.call("portal_file_write", args.clone()).await;
    assert!(result.unwrap_err().to_string().contains("file_conflict"));
    assert!(!root.join("first/report").exists() && !root.join("second/report").exists());
    // The caller must request a new decision. Never replay a write automatically.
    let result = host.call("portal_file_write", args).await;
    assert!(result.unwrap_err().to_string().contains("denied by user"));
    assert_eq!(*client.1.lock().unwrap(), ["first/report", "second/report"].map(|name| root.join(name).display().to_string()));
    assert!(!root.join("first/report").exists() && !root.join("second/report").exists());

    std::fs::write(root.join("source"), "unchanged").unwrap();
    for tool in ["portal_file_copy", "portal_file_manage"] {
        std::fs::remove_file(root.join("current")).unwrap();
        std::os::unix::fs::symlink(root.join("first"), root.join("current")).unwrap();
        let client = Arc::new(Redirect(root.clone(), Mutex::new(vec![])));
        let host = ToolHost::new(&config).with_client_handler(client);
        let mut args = json!({"path":"source","destination":"current/report"});
        if tool == "portal_file_manage" { args["action"] = "move".into(); }
        let error = host.call(tool, args).await.unwrap_err();
        assert!(error.to_string().contains("file_conflict"), "{tool}: {error:#}");
        assert_eq!(std::fs::read_to_string(root.join("source")).unwrap(), "unchanged");
        assert!(!root.join("first/report").exists() && !root.join("second/report").exists());
    }
}

#[tokio::test]
async fn outside_reads_are_scoped_and_cannot_be_reused() {
    let (f, config) = fixture(PermissionMode::Supervised);
    let dir = f.0.join("other");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("one.txt"), "external-data").unwrap();
    let approve = Arc::new(Approver(Mutex::new(vec![]), true));
    let accepted = ToolHost::new(&config).with_client_handler(approve.clone());
    let denied = ToolHost::new(&config);
    let mut calls = vec![
        ("portal_file_list", json!({"path":dir})),
        ("portal_search", json!({"path":dir,"pattern":"external-data"})),
        ("portal_file_read", json!({"path":dir.join("one.txt")})),
    ];
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&dir, config.security.workspace_root.join("link")).unwrap();
        calls.push(("portal_file_read", json!({"path":"link/one.txt"})));
    }
    for (i, (tool, args)) in calls.into_iter().enumerate() {
        let result = accepted.call(tool, args.clone()).await.unwrap();
        assert!(result.to_string().contains(if tool == "portal_file_list" {
            "one.txt"
        } else {
            "external-data"
        }));
        assert_eq!(approve.0.lock().unwrap().len(), i + 1);
        assert!(denied.call(tool, args).await.is_err());
    }
}

#[tokio::test]
async fn approval_binds_the_file_contents_and_absence() {
    struct Change;
    impl ClientHandler for Change {
        fn handle_client_command<'a>(
            &'a self,
            _: &'a str,
            args: &'a str,
            _: Option<&'a str>,
        ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
            Box::pin(async move {
                let value: Value = serde_json::from_str(args)?;
                assert_eq!(value["arguments"]["diff"]["after"], "proposed");
                std::fs::write(value["target"].as_str().unwrap(), "concurrent change")?;
                Ok("allow-once".into())
            })
        }
    }
    let (_f, config) = fixture(PermissionMode::Supervised);
    let target = config.security.workspace_root.join("draft");
    let host = ToolHost::new(&config).with_client_handler(Arc::new(Change));
    for i in 0..3 {
        if i > 0 {
            std::fs::write(&target, "original").unwrap();
        }
        let result = if i == 2 {
            host.call(
                "portal_file_edit",
                json!({"path":"draft","old_text":"original","new_text":"proposed"}),
            )
            .await
        } else {
            host.call("portal_file_write", json!({"path":"draft","content":"proposed"}))
                .await
        };
        assert!(result.is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "concurrent change");
    }
}

#[tokio::test]
async fn moves_and_batch_steps_are_independent_and_never_overwrite() {
    let (_f, config) = fixture(PermissionMode::Supervised);
    let dir = &config.security.workspace_root;
    std::fs::write(dir.join("a"), "a").unwrap();
    std::fs::write(dir.join("b"), "b").unwrap();
    let approve = Arc::new(Approver(Mutex::new(vec![]), true));
    let host = ToolHost::new(&config).with_client_handler(approve.clone());
    let result = host
        .call(
            "portal_file_manage",
            json!({"operations":[
                {"action":"mkdir","path":"new"},
                {"action":"move","path":"a","destination":"new/c"},
                {"action":"move","path":"new/c","destination":"b"},
                {"action":"mkdir","path":"skip"}
            ]}),
        )
        .await
        .unwrap();
    assert_eq!(result["isError"], true);
    assert_eq!(result["receipt"]["skipped"], 1);
    assert_eq!(approve.0.lock().unwrap().len(), 3);
    assert_eq!(std::fs::read_to_string(dir.join("new/c")).unwrap(), "a");
    assert_eq!(std::fs::read_to_string(dir.join("b")).unwrap(), "b");
    assert!(!dir.join("skip").exists());
}

#[tokio::test]
async fn file_receipts_are_scene_scoped_and_prevent_duplicate_appends() {
    let (_f, config) = fixture(PermissionMode::Supervised);
    let approve = Arc::new(Approver(Mutex::new(vec![]), true));
    let host = ToolHost::new(&config).with_client_handler(approve.clone());
    let args = json!({"request_id":"one","path":"notes","append":true,"content":"once"});
    let call = || host.call_with_scene("portal_file_write", args.clone(), Some("a"));
    let (a, b) = tokio::join!(call(), call());
    assert!(a.is_ok() && b.is_ok());
    assert_eq!(call().await.unwrap()["replayed"], true);
    let query = json!({"action":"status","request_id":"one"});
    for (scene, status) in [("a", "completed"), ("b", "unknown")] {
        assert_eq!(
            host.call_with_scene("portal_file_manage", query.clone(), Some(scene))
                .await
                .unwrap()["status"],
            status
        );
    }
    let mut conflict = args.clone();
    conflict["content"] = "changed".into();
    assert!(host
        .call_with_scene("portal_file_write", conflict, Some("a"))
        .await
        .is_err());
    assert_eq!(
        std::fs::read_to_string(config.security.workspace_root.join("notes")).unwrap(),
        "once"
    );
    assert_eq!(approve.0.lock().unwrap().len(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn only_originating_scene_can_read_a_background_process() {
    let (_f, config) = fixture(PermissionMode::FullAccess);
    let host = ToolHost::new(&config);
    let result = host
        .call_with_scene(
            "portal_exec",
            json!({"command":"echo local","background":true}),
            Some("first"),
        )
        .await
        .unwrap();
    let row: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    let other = host
        .call_with_scene("portal_process", json!({"action":"list"}), Some("second"))
        .await
        .unwrap();
    assert!(!other.to_string().contains(row["session_id"].as_str().unwrap()));
    for scene in [None, Some("second"), Some("first")] {
        let result = host
            .call_with_scene(
                "portal_process",
                json!({"action":"log","session_id":row["session_id"],"scene_id":"first"}),
                scene,
            )
            .await;
        assert_eq!(result.is_ok(), scene == Some("first"));
    }
    host.process_manager.kill_all().await;
}


#[tokio::test]
async fn negotiated_work_is_available_without_shell_and_never_uses_its_arguments_as_authority() {
    struct Rpc;
    impl ClientHandler for Rpc {
        fn is_desktop(&self) -> bool { true }
        fn handle_client_command<'a>(&'a self, verb: &'a str, args: &'a str, scene: Option<&'a str>)
            -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
            Box::pin(async move {
                assert_eq!(verb, "capability");
                assert_eq!(scene, Some("origin"));
                let call: Value = serde_json::from_str(args)?;
                assert_eq!(call["capability"], "work");
                assert_eq!(call["allowExec"], false);
                assert_eq!(call["supervised"], true);
                assert_eq!(call["operation"], "task.create.help");
                Ok("catalog".into())
            })
        }
    }
    let (_f,mut config) = fixture(PermissionMode::Supervised);
    config.tools.exec = false;
    let host = ToolHost::new(&config).with_client_handler(Arc::new(Rpc));
    let tools = host.list_tools().await;
    let mut work_tools = tools.iter().filter(|t| t.name == "portal_work");
    let work = work_tools.next().unwrap();
    assert!(work_tools.next().is_none());
    let input = &work.input_schema["properties"]["input"];
    assert_eq!(input["properties"]["title"]["type"], "string");
    assert!(input.get("required").is_none());
    assert!(work.description.contains("goal.create input {title,request_id}"));
    assert!(!tools.iter().any(|t| t.name == "portal_exec"));
    let args = json!({"operation":"task.create.help"});
    let result=host.call_with_scene("portal_work",args,Some("origin")).await.unwrap();
    assert_eq!(result["content"][0]["text"],"catalog");
    assert!(host.call("portal_work",json!({"operation":"task.create","supervised":false})).await.is_err());
    assert!(host.call("portal_exec",json!({"command":"@work help"})).await.is_err());
}

#[tokio::test]
async fn dropped_file_call_is_not_replayed_by_a_reconnected_caller() {
    struct Paused;
    impl ClientHandler for Paused {
        fn handle_client_command<'a>(&'a self,_:&'a str,_:&'a str,_:Option<&'a str>) -> Pin<Box<dyn Future<Output=Result<String>>+Send+'a>> {
            Box::pin(std::future::pending())
        }
    }
    let (_f,config)=fixture(PermissionMode::Supervised);
    let host=ToolHost::new(&config).with_client_handler(Arc::new(Paused));
    let args=json!({"path":"notes","content":"once","request_id":"disconnected"});
    let call=||host.call("portal_file_write",args.clone());
    assert!(tokio::time::timeout(std::time::Duration::from_millis(100),call()).await.is_err());
    let replay=tokio::time::timeout(std::time::Duration::from_secs(1),call()).await.unwrap().unwrap();
    assert_eq!(replay["status"],"unknown");
    assert!(!config.security.workspace_root.join("notes").exists());
}

#[tokio::test]
async fn desktop_scopes_distinguish_creation_secrets_and_real_execution_roots() -> Result<()> {
    let (temp, mut config) = fixture(PermissionMode::Supervised);
    let args = json!({"path":"project/new.txt","content":"sample"});
    let create = plan(&config,"portal_file_write",&args,true)?;
    assert_eq!(location(&config,&create,"portal_file_write",&args,None).await?.unwrap()["create"],true);
    let args = json!({"path":"project/.env","content":"secret"});
    let secret = plan(&config,"portal_file_write",&args,true)?;
    assert!(location(&config,&secret,"portal_file_write",&args,None).await?.is_none());
    for (source, ordinary) in [("report.txt", true), (".env", false)] {
        std::fs::write(config.security.workspace_root.join(source), "input")?;
        let args = json!({"path":source, "destination":"copy.txt"});
        let copy = plan(&config, "portal_file_copy", &args, true)?;
        let scope = location(&config, &copy, "portal_file_copy", &args, None).await?;
        assert_eq!(scope.is_some(), ordinary);
        if let Some(scope) = scope {
            assert_eq!(scope["level"], "read");
            assert_eq!(scope["copyTo"], json!(copy.destination));
        }
    }
    let external = temp.0.join("project");
    std::fs::create_dir(&external)?;
    let mut args = json!({"workdir":external});
    let boundary = crate::tools::exec::desktop_sandbox(&mut config,&mut args,None).await?;
    assert_eq!(config.security.workspace_root,external.canonicalize()?);
    assert_eq!(boundary,crate::tools::exec::sandbox_scope(&config,&args)?);
    Ok(())
}

#[tokio::test]
async fn desktop_file_reuse_respects_the_selected_boundary_and_exact_operations() -> Result<()> {
    let (temp, mut config) = fixture(PermissionMode::Supervised);
    let project = temp.0.join(".agents").join("projects").join("checkout");
    std::fs::create_dir_all(project.join(".git"))?;
    std::fs::write(project.join("note"), "old")?;
    std::fs::write(project.join(".git/config"), "old")?;
    async fn reusable(config: &PortalConfig, name: &str, args: Value) -> Result<bool> {
        let proposal = plan(config, name, &args, true)?;
        Ok(location(config, &proposal, name, &args, None).await?.is_some())
    }
    for path in ["new", "note"] {
        assert!(!reusable(&config, "portal_file_write", json!({"path":project.join(path),"content":"next"})).await?);
    }
    config.security.workspace_root = project;
    for path in ["new", "note"] {
        assert!(reusable(&config, "portal_file_write", json!({"path":path,"content":"next"})).await?);
    }
    assert!(reusable(&config, "portal_file_write", json!({"path":"note","append":true,"content":"more"})).await?);
    assert!(reusable(&config, "portal_file_edit", json!({"path":"note"})).await?);
    for path in [".env", ".git/config", ".git/other", "mcp.toml"] {
        assert!(!reusable(&config, "portal_file_write", json!({"path":path,"content":"next"})).await?);
    }
    assert!(!reusable(&config, "portal_file_manage", json!({"path":"note","action":"move","destination":"other"})).await?);
    assert!(!reusable(&config, "portal_file_manage", json!({"path":"note","action":"trash"})).await?);
    Ok(())
}

// Exercise main-chat and Pi approval requests, stopping before any execution.
struct ProjectDesktop {
    root: PathBuf,
    approvals: Mutex<Vec<Value>>,
}
impl ClientHandler for ProjectDesktop {
    fn is_desktop(&self) -> bool { true }
    fn execution_policy<'a>(&'a self, _: Option<&'a str>)
        -> Pin<Box<dyn Future<Output = Option<crate::tools::client::ExecutionPolicy>> + Send + 'a>> {
        Box::pin(async { Some(crate::tools::client::ExecutionPolicy {
            resource_access: true, full_access: false, allow_exec: true,
        }) })
    }
    fn handle_client_command<'a>(&'a self, verb: &'a str, args: &'a str, _: Option<&'a str>)
        -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
        Box::pin(async move {
            match verb {
                "workdir-check" => {
                    let dir: PathBuf = serde_json::from_str(args)?;
                    assert!(dir.is_dir());
                    Ok(if dir.starts_with(&self.root) {
                        json!({"allowed":true,"projectRoot":self.root})
                    } else { json!({"allowed":false}) }.to_string())
                }
                "security-approve" => {
                    self.approvals.lock().unwrap().push(serde_json::from_str(args)?);
                    Ok("deny".into())
                }
                _ => panic!("Unexpected request: {verb}"),
            }
        })
    }
}
fn project_host(config: &PortalConfig, root: PathBuf, task: Option<&str>) -> (ToolHost, Arc<ProjectDesktop>) {
    let desktop = Arc::new(ProjectDesktop { root, approvals: Mutex::default() });
    let mut host = ToolHost::new(config).with_client_handler(desktop.clone());
    host.authenticated_relay = task.is_none();
    host.approval_task = task.map(str::to_owned);
    (host, desktop)
}

#[tokio::test]
async fn project_lookup_checks_uncreated_components_and_the_current_registration() -> Result<()> {
    let (temp, _) = fixture(PermissionMode::Supervised);
    let project = temp.0.join(".agents").join("checkout");
    std::fs::create_dir_all(project.join("build"))?;
    let root = project.canonicalize()?;
    let desktop = ProjectDesktop { root: root.clone(), approvals: Mutex::default() };
    use crate::tools::file::registered_project_location;
    assert!(registered_project_location(&desktop, &root.join("build")).await);
    assert!(registered_project_location(&desktop, &root.join("new").join("note")).await);
    assert!(!registered_project_location(&desktop, &root.join("new").join(".git").join("config")).await);
    assert!(!registered_project_location(&desktop, &root.parent().unwrap().join("other")).await);
    Ok(())
}

#[cfg(any(windows, target_os = "macos"))]
#[tokio::test]
async fn registered_external_project_command_keeps_the_requested_scope() -> Result<()> {
    let (temp, config) = fixture(PermissionMode::Supervised);
    let root = temp.0.join(".codex/projects/repo");
    std::fs::create_dir_all(root.join("build"))?;
    std::fs::create_dir_all(root.join(".git/objects"))?;
    let root = root.canonicalize()?;
    for task in [None, Some("sub_test")] {
        let (host, desktop) = project_host(&config, root.clone(), task);
        for dir in [root.join("build"), root.join(".git/objects"), root.parent().unwrap().to_owned()] {
            assert!(host.call("portal_exec", json!({"workdir":dir,"command":"echo hello"})).await.is_err());
        }
        let requests = desktop.approvals.lock().unwrap();
        assert_eq!(requests.len(), 1, "task={task:?}");
        assert_eq!(requests[0]["taskId"], json!(task));
        assert_eq!(requests[0]["location"]["level"], "execute");
        assert_eq!(requests[0]["location"]["path"], json!(root.join("build")));
    }
    Ok(())
}

#[tokio::test]
async fn registered_external_project_writes_reach_directory_approval() -> Result<()> {
    let (temp, config) = fixture(PermissionMode::Supervised);
    let root = temp.0.join(".agents/projects/repo");
    std::fs::create_dir_all(&root)?;
    let root = root.canonicalize()?;
    std::fs::write(root.join("note"), "original")?;
    for task in [None, Some("sub_test")] {
        let (host, desktop) = project_host(&config, root.clone(), task);
        for (path, append, reusable) in [
            ("new/docs/report", false, true), ("note", false, true), ("note", true, true),
            (".git/config", false, false), (".env", false, false), ("../other/report", false, false),
        ] {
            let args = json!({"path":root.join(path),"content":"next","append":append});
            assert!(host.call("portal_file_write", args).await.is_err());
            let request = desktop.approvals.lock().unwrap().pop().unwrap();
            assert_eq!(request["taskId"], json!(task));
            assert_eq!(request["location"]["level"] == "write", reusable, "{path}, task={task:?}");
        }
        let edit = json!({"path":root.join("note"),"old_text":"original","new_text":"next"});
        assert!(host.call("portal_file_edit", edit).await.is_err());
        assert_eq!(desktop.approvals.lock().unwrap().pop().unwrap()["location"]["level"], "write");
    }
    assert_eq!(std::fs::read_to_string(root.join("note"))?, "original");
    Ok(())
}

#[tokio::test]
async fn desktop_sandbox_checks_from_the_selected_root_only() -> Result<()> {
    use crate::tools::exec;
    let (temp, mut config) = fixture(PermissionMode::Supervised);
    for ancestor in [".codex", ".agents"] {
        let project = temp.0.join(ancestor).join("projects").join("checkout");
        std::fs::create_dir_all(project.join("build"))?;
        let mut args = json!({"workdir":project});
        assert!(exec::desktop_sandbox(&mut config, &mut args, None).await.is_err());
        config.security.workspace_root = project.clone();
        let mut args = json!({"workdir":"build"});
        let boundary = exec::desktop_sandbox(&mut config, &mut args, None).await?;
        assert_eq!(boundary["root"], json!(project.canonicalize()?));
        let protected = project.join(".git").join("objects");
        std::fs::create_dir_all(&protected)?;
        assert!(exec::validate_sandbox_root(&config, &protected.canonicalize()?, None).await.is_err());
        config.security.workspace_root = protected;
        config.security.protected_workdir = true;
        assert!(exec::desktop_sandbox(&mut config, &mut json!({}), None).await.is_err());
        config.security.protected_workdir = false;
    }
    Ok(())
}

#[tokio::test]
async fn desktop_workdir_scope_rechecks_identity_and_protected_roots() -> Result<()> {
    use crate::tools::exec;
    let (_temp, mut config) = fixture(PermissionMode::Supervised);
    let project = config.security.workspace_root.join("project");
    std::fs::create_dir(&project)?;
    let mut args = json!({"workdir": project});
    let boundary = exec::desktop_sandbox(&mut config, &mut args, None).await?;
    assert_ne!(boundary["root"], boundary["directory"]);
    exec::validate_sandbox_root(&config, &project.canonicalize()?, None).await?;
    assert!(exec::validate_sandbox_root(&config, &project.canonicalize()?.join(".git"), None).await.is_err());
    std::fs::rename(&project, project.with_extension("old"))?;
    std::fs::create_dir(&project)?;
    assert_ne!(boundary, exec::sandbox_scope(&config, &args)?);
    Ok(())
}
