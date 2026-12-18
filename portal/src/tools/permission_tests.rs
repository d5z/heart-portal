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
async fn changing_mode_never_releases_an_already_requested_approval() {
    struct Queued(std::sync::atomic::AtomicBool, bool);
    impl ClientHandler for Queued {
        fn live_permission_mode(&self) -> Pin<Box<dyn Future<Output = Option<PermissionMode>> + Send + '_>> {
            Box::pin(async move {
                let changed = self.0.load(std::sync::atomic::Ordering::Relaxed) && self.1;
                Some(if changed { PermissionMode::FullAccess } else { PermissionMode::Supervised })
            })
        }
        fn handle_client_command<'a>(&'a self, verb: &'a str, _: &'a str, _: Option<&'a str>)
            -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
            assert_eq!(verb, "security-approve");
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
            Box::pin(async { Ok("use-current-mode".into()) })
        }
    }
    for verified in [false, true] {
        let (_root, config) = fixture(PermissionMode::Supervised);
        let host = ToolHost::new(&config).with_client_handler(Arc::new(Queued(false.into(), verified)));
        let write = host.call("portal_file_write", json!({"path":"report.txt","content":"ready"})).await;
        assert!(write.is_err());
        assert!(!config.security.workspace_root.join("report.txt").exists());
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
fn shell_escalation_is_explicit_and_never_creates_persistent_host_sessions() {
    let (_f, config) = fixture(PermissionMode::Supervised);
    assert_eq!(plan(&config, "portal_exec", &json!({"command":"echo ordinary"})).unwrap().decision, Decision::Ask);
    assert_eq!(plan(&config, "portal_process", &json!({"action":"poll"})).unwrap().decision, Decision::Allow);
    assert_eq!(plan(&config, "portal_process", &json!({"action":"write"})).unwrap().decision, Decision::Ask);
    let args = json!({"command":"echo outside", "sandbox_permissions":"require_escalated", "justification":"needs host tools"});
    let host = plan(&config, "portal_exec", &args).unwrap();
    assert_eq!(host.decision, Decision::Ask);
    assert!(host.host_command);
    let mut background = args.clone(); background["background"] = json!(true);
    assert!(plan(&config, "portal_exec", &background).is_err());
    let mut no_reason = args; no_reason["justification"] = json!("");
    assert!(plan(&config, "portal_exec", &no_reason).is_err());
    assert!(plan(&config, "portal_exec", &json!({"command":"echo", "sandbox_permissions":"approve-me"})).is_err());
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
    let result = host.call("portal_file_write", json!({"path":"current/report","content":"test"})).await;
    assert!(result.unwrap_err().to_string().contains("denied by user"));
    assert_eq!(*client.1.lock().unwrap(), ["first/report", "second/report"].map(|name| root.join(name).display().to_string()));
    assert!(!root.join("first/report").exists() && !root.join("second/report").exists());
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
