//! A task-scoped, authenticated tool broker. Pi has no built-in tools; the only
//! registered tools forward to ToolHost, preserving policy, approvals and sandboxing.
use anyhow::Result;
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc};
use tokio::{io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader}, net::TcpListener, task::{JoinHandle, JoinSet}};
use crate::{config::PortalConfig, tools::{ToolHost, client::ClientHandler, security::{self, Decision}}};
use super::task_tools::TaskTools;
use subtle::ConstantTimeEq;

const ALLOWED: &[&str] = &["portal_exec", "portal_process", "portal_file_read", "portal_file_copy", "portal_file_write", "portal_file_edit", "portal_file_list", "portal_search", "portal_web_fetch", "portal_screenshot"];
pub struct ToolBridge { pub port: u16, pub token: String, pub extension: PathBuf, task: JoinHandle<()>, host: ToolHost }
impl ToolBridge {
    /// `tools` names the task the bridge serves. It is what every call through the bridge carries, and what makes
    /// the processes those calls start the task's own.
    pub fn start(mut config: PortalConfig, handler: Arc<dyn ClientHandler>, scene: Option<String>, directory: PathBuf, tools: Option<TaskTools>)
        -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Self>> + Send>> {
      Box::pin(async move {
        config.subagent.enabled = false;
        config.subagent.auto_install = false;
        config.kits_enabled = false;
        config.tools.custom_tools_enabled = false;
        let runtime = crate::tools::status::RuntimeStatus::for_bridge(&config);
        let mut host = ToolHost::new_with_runtime(&config, runtime).with_client_handler(handler);
        host.task = tools;
        let definitions: Vec<_> = host.list_tools().await.into_iter()
            .filter(|tool| ALLOWED.contains(&tool.name.as_str())
                && security::decide(config.security.permission_mode, &tool.name) != Decision::Deny)
            .map(|mut tool| {
                if tool.name == "portal_exec" {
                    tool.input_schema["properties"]["max_output_bytes"]["description"] =
                        json!("Foreground output budget in UTF-8 bytes (default 16000); request more only if needed.");
                }
                json!({"name":tool.name,"description":tool.description,"inputSchema":tool.input_schema})
            }).collect();
        tokio::fs::create_dir_all(&directory).await?;
        let extension = directory.join(format!("tool-bridge-{}.mjs", uuid::Uuid::new_v4()));
        let source = include_str!("tool_bridge.mjs").replace("/*PORTAL_TOOL_DEFINITIONS*/[]", &serde_json::to_string(&definitions)?);
        tokio::fs::write(&extension, source).await?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let token = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
        let expected = token.clone();
        let cleanup_host = host.clone();
        let task = tokio::spawn(async move {
            let mut calls = JoinSet::new();
            loop {
                tokio::select! {
                    connection = listener.accept() => {
                        let Ok((stream, _)) = connection else { break; };
                        if calls.len() >= 4 { drop(stream); continue; }
                        let host = host.clone(); let token = expected.clone(); let scene = scene.clone();
                        calls.spawn(async move {
                            let (read, mut write) = stream.into_split();
                            let mut reader = BufReader::new(read);
                            let mut line = String::new();
                            let parsed = tokio::time::timeout(std::time::Duration::from_secs(5),
                                (&mut reader).take(1_048_577).read_line(&mut line)).await;
                            if !matches!(parsed, Ok(Ok(_))) || line.len() > 1_048_576 || !line.ends_with('\n') { return; }
                            let value: Value = match serde_json::from_str(&line) { Ok(v) => v, Err(_) => return };
                            let provided = value["token"].as_str().unwrap_or("");
                            if !bool::from(provided.as_bytes().ct_eq(token.as_bytes())) { return; }
                            let name = value["tool"].as_str().unwrap_or("");
                            if !ALLOWED.contains(&name) || !value["arguments"].is_object() { return; }
                            let mut closed = [0];
                            let result = tokio::select! {
                                result = host.call_with_scene(name, value["arguments"].clone(), scene.as_deref()) => result,
                                _ = reader.read(&mut closed) => return,
                            };
                            let value = result.unwrap_or_else(|e| json!({"isError":true,"content":[{"type":"text","text":e.to_string()}]}));
                            if let Ok(mut bytes) = serde_json::to_vec(&value) { bytes.push(b'\n'); let _ = write.write_all(&bytes).await; }
                        });
                    }
                    _ = calls.join_next(), if !calls.is_empty() => {}
                }
            }
        });
        Ok(Self { port, token, extension, task, host: cleanup_host })
      })
    }

    /// Stops what the task's tool calls started and is still running: Portal's children in process groups of
    /// their own, outside the group pi runs in. Answers whether something of it may still be running, and `None`
    /// when nothing of theirs was running.
    #[cfg(unix)]
    pub async fn stop_tools(&self) -> Option<bool> {
        match &self.host.task {
            Some(tools) => tools.stop_all().await,
            None => None,
        }
    }
}
impl Drop for ToolBridge {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.extension);
        let host = self.host.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { host.process_manager.kill_all().await; });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::PermissionMode, tools::client::NoClientHandler};
    async fn request(bridge: &ToolBridge, token: &str, tool: &str, args: Value) -> Option<Value> {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", bridge.port)).await.unwrap();
        stream.write_all(format!("{}\n", json!({"token":token,"tool":tool,"arguments":args})).as_bytes()).await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut response = String::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), reader.read_line(&mut response)).await.unwrap().unwrap();
        serde_json::from_str(&response).ok()
    }
    #[tokio::test]
    async fn broker_enforces_identity_policy_and_single_tool_allowlist() {
        let root = std::env::temp_dir().join(format!("portal-bridge-test-{}", uuid::Uuid::new_v4()));
        let mut config = PortalConfig::default();
        config.security.workspace_root = root.join("workspace");
        config.prepare_workspace().unwrap();
        config.security.permission_mode = PermissionMode::Supervised;
        let bridge = ToolBridge::start(config.clone(), Arc::new(NoClientHandler), Some("child-task".into()), root.join("bridge"), None).await.unwrap();
        let extension_source = std::fs::read_to_string(&bridge.extension).unwrap();
        assert!(extension_source.contains("portal_screenshot"), "restricted child should receive the built-in screenshot tool");
        let args = json!({"path":"notes.txt", "content":"child"});
        assert!(request(&bridge,"forged","portal_file_write", args.clone()).await.is_none());
        assert!(!config.security.workspace_root.join("notes.txt").exists());
        let result = request(&bridge,&bridge.token,"portal_file_write", args.clone()).await.unwrap();
        assert_eq!(result["isError"], true);
        assert!(!config.security.workspace_root.join("notes.txt").exists());
        std::fs::write(config.security.workspace_root.join("notes.txt"), "child").unwrap();
        let result = request(&bridge,&bridge.token,"portal_exec",json!({"command":"echo forbidden", "sandbox_permissions":"require_escalated", "justification":"test host operation", "approved":true})).await.unwrap();
        assert_eq!(result["isError"],true);
        assert!(request(&bridge,&bridge.token,"portal_subagent_spawn",json!({})).await.is_none());
        let extension = bridge.extension.clone(); drop(bridge);
        assert!(!extension.exists());
        config.security.permission_mode = PermissionMode::ReadOnly;
        let bridge = ToolBridge::start(config.clone(), Arc::new(NoClientHandler), None, root.join("bridge"), None).await.unwrap();
        let extension_source = std::fs::read_to_string(&bridge.extension).unwrap();
        assert!(extension_source.contains(r#""name":"portal_file_read""#));
        assert!(!extension_source.contains(r#""name":"portal_exec""#));
        assert!(!extension_source.contains(r#""name":"portal_file_write""#));
        assert_eq!(request(&bridge,&bridge.token,"portal_file_write",args).await.unwrap()["isError"],true);
        assert_ne!(request(&bridge,&bridge.token,"portal_file_read",json!({"path":"notes.txt"})).await.unwrap()["isError"],true);
        drop(bridge);
        tokio::task::yield_now().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    // ── what a task's tool calls start is on the task's record (D8) ──

    #[cfg(unix)]
    mod recorded {
        use super::*;
        use crate::subagent::{ledger::{Ledger, ToolGroup}, reap};
        use std::path::Path;
        use std::time::Duration;

        /// The host Heart calls, a task that is running in its ledger, and the tool bridge of that task.
        struct Fixture { root: PathBuf, heart: ToolHost, bridge: ToolBridge }

        impl Fixture {
            async fn new(tag: &str) -> Self {
                let root = std::env::temp_dir().join(format!("portal-bridge-{tag}-{}", uuid::Uuid::new_v4()));
                let mut config = PortalConfig::default();
                config.security.workspace_root = root.join("workspace");
                config.prepare_workspace().unwrap();
                config.security.permission_mode = PermissionMode::FullAccess;
                config.subagent.state_dir = Some(root.join("state").display().to_string());
                let heart = ToolHost::new(&config);
                {
                    let mut ledger = heart.subagent.ledger.lock().await;
                    ledger.start_task("sub_task", "scene-42", "Refactor auth", &root.display().to_string(), Some("desktop-1"));
                    ledger.start_task("sub_other", "scene-42", "Write the notes", &root.display().to_string(), Some("desktop-1"));
                    for record in &mut ledger.tasks {
                        record.tool_groups = Some(Vec::new());
                    }
                    ledger.save().unwrap();
                }
                let tools = TaskTools::new("sub_task", Arc::clone(&heart.subagent.ledger));
                let bridge = ToolBridge::start(config, Arc::new(NoClientHandler), None, root.join("bridge"), Some(tools)).await.unwrap();
                Self { root, heart, bridge }
            }

            /// The groups on a task's record, as the ledger file has them.
            fn groups(&self, task: &str) -> Vec<ToolGroup> {
                Ledger::load(self.root.join("state/ledger.json")).task(task).unwrap().tool_groups.clone().unwrap()
            }

            async fn groups_become(&self, task: &str, count: usize) -> Vec<ToolGroup> {
                for _ in 0..200 {
                    let groups = self.groups(task);
                    if groups.len() == count { return groups; }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                panic!("{task} never had {count} group(s) on record: {:?}", self.groups(task));
            }

            /// A script that sits there, writes its PID to `<name>.pid` and every signal it can catch to `<name>.signals`.
            fn watch(&self, name: &str) -> String {
                let script = self.root.join("watch.sh");
                std::fs::write(&script, r#"for signal in HUP INT QUIT TERM USR1 USR2; do trap "echo $signal >> '$1/$2.signals'" $signal; done
echo $$ > "$1/$2.pid"
while :; do sleep 0.2; done
"#).unwrap();
                format!("/bin/sh '{}' '{}' {name}", script.display(), self.root.display())
            }

            async fn pid(&self, name: &str) -> i32 {
                for _ in 0..200 {
                    if let Some(pid) = std::fs::read_to_string(self.root.join(format!("{name}.pid"))).ok().and_then(|text| text.trim().parse().ok()) {
                        return pid;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                panic!("{name} did not start");
            }

            fn signals(&self, name: &str) -> String {
                std::fs::read_to_string(self.root.join(format!("{name}.signals"))).unwrap_or_default()
            }

            async fn close(self) {
                self.heart.process_manager.kill_all().await;
                drop(self.bridge);
                tokio::time::sleep(Duration::from_millis(100)).await;
                let _ = std::fs::remove_dir_all(&self.root);
            }
        }

        fn running(pid: i32) -> bool {
            let output = std::process::Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().unwrap();
            let state = String::from_utf8_lossy(&output.stdout).trim().to_string();
            !state.is_empty() && !state.starts_with('Z')
        }

        fn session(started: &Value) -> Value {
            assert_ne!(started["isError"], true, "{started}");
            serde_json::from_str(started["content"][0]["text"].as_str().unwrap()).unwrap()
        }

        fn is_on_record(path: &Path, group: &ToolGroup) -> bool {
            Ledger::load(path.to_path_buf()).tasks.iter().any(|record| record.tool_groups.as_ref().is_some_and(|groups| groups.contains(group)))
        }

        #[tokio::test]
        async fn a_foreground_call_of_a_task_is_on_its_record_until_it_ends() {
            let f = Fixture::new("foreground").await;
            let (port, token) = (f.bridge.port, f.bridge.token.clone());
            let call = tokio::spawn(async move {
                let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                stream.write_all(format!("{}\n", json!({"token":token,"tool":"portal_exec","arguments":{"command":"sleep 1"}})).as_bytes()).await.unwrap();
                let mut response = String::new();
                BufReader::new(stream).read_line(&mut response).await.unwrap();
                serde_json::from_str::<Value>(&response).unwrap()
            });
            // While it runs: the group and when its leader started, on the task that made the call and on no other.
            let groups = f.groups_become("sub_task", 1).await;
            assert_eq!(reap::started(groups[0].pgid).as_deref(), Some(groups[0].started.as_str()));
            assert!(running(groups[0].pgid));
            assert_eq!(f.groups("sub_other"), vec![]);
            // The call has answered: the group is off the record by then, in the file too.
            assert_ne!(call.await.unwrap()["isError"], true);
            assert_eq!(f.groups("sub_task"), vec![]);
            assert_eq!(f.heart.subagent.ledger.lock().await.task("sub_task").unwrap().tool_groups, Some(vec![]));
            f.close().await;
        }

        #[tokio::test]
        async fn a_call_that_is_abandoned_or_timed_out_comes_off_the_record_with_its_process() {
            let f = Fixture::new("abandoned").await;
            // The caller hangs up: the call is dropped and its process killed.
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", f.bridge.port)).await.unwrap();
            stream.write_all(format!("{}\n", json!({"token":f.bridge.token,"tool":"portal_exec","arguments":{"command":"sleep 30"}})).as_bytes()).await.unwrap();
            let group = f.groups_become("sub_task", 1).await.remove(0);
            drop(stream);
            f.groups_become("sub_task", 0).await;
            assert!(!running(group.pgid));
            // The call runs into its own time limit.
            let timed_out = request(&f.bridge, &f.bridge.token, "portal_exec", json!({"command":"sleep 30", "timeout_secs":1})).await.unwrap();
            assert_eq!(timed_out["failure_code"], "command_timeout");
            assert_eq!(f.groups("sub_task"), vec![]);
            f.close().await;
        }

        #[tokio::test]
        async fn a_background_session_of_a_task_is_on_its_record_until_it_exits_or_is_killed() {
            let f = Fixture::new("background").await;
            // One that exits by itself.
            let brief = session(&request(&f.bridge, &f.bridge.token, "portal_exec", json!({"command":"sleep 1", "background":true})).await.unwrap());
            let groups = f.groups("sub_task");
            assert_eq!(groups.len(), 1, "on record when the call answers");
            assert_eq!(groups[0].pgid, brief["pid"].as_i64().unwrap() as i32);
            assert_eq!(reap::started(groups[0].pgid).as_deref(), Some(groups[0].started.as_str()));
            f.groups_become("sub_task", 0).await;
            // One that is killed.
            let long = session(&request(&f.bridge, &f.bridge.token, "portal_exec", json!({"command":"sleep 30", "background":true})).await.unwrap());
            let group = f.groups_become("sub_task", 1).await.remove(0);
            assert_eq!(group.pgid, long["pid"].as_i64().unwrap() as i32);
            let killed = request(&f.bridge, &f.bridge.token, "portal_process", json!({"action":"kill", "session_id":long["session_id"]})).await.unwrap();
            assert_ne!(killed["isError"], true, "{killed}");
            f.groups_become("sub_task", 0).await;
            assert!(!running(group.pgid));
            assert_eq!(f.groups("sub_other"), vec![]);
            f.close().await;
        }

        #[tokio::test]
        async fn what_heart_starts_itself_is_on_no_tasks_record_and_is_left_alone_when_the_task_ends() {
            let f = Fixture::new("heart").await;
            let ledger = f.root.join("state/ledger.json");
            // Heart calls the same tools on its own host, with no task: a long service in the background, and a
            // command it waits for. Neither is written down anywhere.
            let service = session(&f.heart.call("portal_exec", json!({"command": f.watch("service"), "background":true})).await.unwrap());
            let service_pid = f.pid("service").await;
            let heart = f.heart.clone();
            let waited = tokio::spawn(async move { heart.call("portal_exec", json!({"command":"sleep 2"})).await.unwrap() });
            tokio::time::sleep(Duration::from_millis(500)).await;
            let recorded = |task: &str| Ledger::load(ledger.clone()).task(task).unwrap().tool_groups.clone();
            assert_eq!((recorded("sub_task"), recorded("sub_other")), (Some(vec![]), Some(vec![])));
            // The task's executor starts the very same command through its bridge, and that one is written down.
            let task = session(&request(&f.bridge, &f.bridge.token, "portal_exec", json!({"command": f.watch("tool"), "background":true})).await.unwrap());
            let tool_pid = f.pid("tool").await;
            let groups = f.groups("sub_task");
            assert_eq!(groups.iter().map(|group| group.pgid).collect::<Vec<_>>(), vec![task["pid"].as_i64().unwrap() as i32]);
            let heart_group = ToolGroup { pgid: service["pid"].as_i64().unwrap() as i32, started: reap::started(service["pid"].as_i64().unwrap() as i32).unwrap() };
            assert!(!is_on_record(&ledger, &heart_group));
            assert_ne!(waited.await.unwrap()["isError"], true);
            assert_eq!(f.groups("sub_task"), groups, "Heart's own call changed nothing");

            // The task ends: what its tool started is stopped, SIGTERM first and SIGKILL after the grace. Nothing came to Heart's.
            let began = tokio::time::Instant::now();
            assert_eq!(f.bridge.stop_tools().await, Some(false));
            assert!(began.elapsed() >= Duration::from_secs(3), "SIGKILL waits for the grace: {:?}", began.elapsed());
            assert!(!running(tool_pid));
            assert_eq!(f.signals("tool"), "TERM\n");
            assert!(running(service_pid), "Heart's service is left running");
            assert_eq!(f.signals("service"), "", "Heart's service got no signal");
            f.groups_become("sub_task", 0).await;
            assert_eq!(f.bridge.stop_tools().await, None, "nothing of the task is running any more");
            f.close().await;
            assert!(!running(service_pid));
        }
    }
}
