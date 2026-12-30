//! A stopped Pi process cannot be resumed by replaying its prompt. Only the
//! unsubmitted file step can be restored, with its original task and inputs.
use super::*;
use crate::permissions::{Answer, Request, Store};
use crate::tools::{client::ClientHandler, exec, file};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Checkpoint {
    budget: Budget,
    route: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grant_route: Option<String>,
    deferred: bool,
    // Task history survives clearing the receipts for one Pi turn.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    progress: Vec<FileStep>,
    results: Vec<Value>,
    #[serde(skip)]
    volatile: Vec<Value>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct FileStep {
    id: String,
    name: String,
    outcome: Outcome,
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum Outcome {
    Read,
    Created,
    Saved,
    Copied,
    Denied,
    Cancelled,
    Blocked,
    Unverified,
    Unavailable,
}

impl FileStep {
    fn new(req: &Request) -> Self {
        use crate::permissions::Impact;
        let path = req.destination().unwrap_or(&req.target);
        Self {
            id: req.id.clone(),
            name: path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned(),
            outcome: match req.impact() {
                Impact::Read if req.destination().is_some() => Outcome::Copied,
                Impact::Read => Outcome::Read,
                Impact::Create => Outcome::Created,
                Impact::Append | Impact::Modify | Impact::ProtectedReplace => Outcome::Saved,
            },
        }
    }
}

impl Checkpoint {
    fn restore_choice(
        &self,
        mut choice: ModelChoice,
        config: &SubagentModelConfig,
    ) -> Result<ModelChoice> {
        // A per-turn gateway fallback is absent from the saved profile. It must
        // match the original worker's full route and credential just like a named ID.
        if choice.managed_default && route_key(&choice, config) != self.route {
            choice.model = Some(String::new());
        }
        anyhow::ensure!(
            route_key(&choice, config) == self.route
                && (self.grant_route.is_none()
                    || grant_route(&self.route, choice.api_key.as_deref()) == self.grant_route),
            "Model route changed"
        );
        Ok(choice)
    }

    fn record_file(&mut self, call_id: &str, tool: &str, step: Option<FileStep>, value: &Value) {
        let failed = value["isError"] == true;
        let read = step
            .as_ref()
            .is_some_and(|s| matches!(s.outcome, Outcome::Read));
        let receipt = json!({"toolCallId":call_id,"toolName":tool,
            "isError":failed,"content":value["content"],"details":{"saved_file":if failed || read {Value::Null}
            else{json!({"path":value["path"],"bytes":value["bytes"]})}}});
        if let Some(step) = step.as_ref().filter(|_| read && !failed) {
            // Pi requires exactly one receipt per call. Never persist read contents or replay a read.
            self.volatile.push(receipt);
            self.results.push(json!({"toolCallId":call_id,"toolName":tool,"isError":true,
                "details":{"unavailable":step.id},
                "content":[{"type":"text","text":"Read completed before restart. Contents unavailable. Do not repeat this operation. Continue independent steps and report any skipped work."}]}));
        } else {
            self.results.push(receipt);
        }
        self.progress.extend(step);
    }

    fn restore_reads(&mut self) {
        for receipt in &mut self.results {
            let Some(id) = receipt["details"]["unavailable"].as_str() else {
                continue;
            };
            if let Some(index) = self
                .volatile
                .iter()
                .position(|r| r["toolCallId"] == receipt["toolCallId"])
            {
                *receipt = self.volatile.swap_remove(index);
            } else if let Some(step) = self.progress.iter_mut().find(|step| step.id == id) {
                step.outcome = Outcome::Unavailable;
            }
        }
    }
}

pub(super) fn route_key(choice: &ModelChoice, config: &SubagentModelConfig) -> String {
    use sha2::{Digest, Sha256};
    let endpoint = if choice.profile.is_some() {
        json!(choice.profile)
    } else {
        json!([config.base_url, config.api])
    };
    format!(
        "{:x}",
        Sha256::digest(
            json!([choice.provider, choice.model, choice.thinking, endpoint]).to_string()
        )
    )
}

// Model credentials are local. Do not expose them to the dialog, logs or ledger.
// Keep the original route check for checkpoints written before scoped grants.
fn grant_route(route: &str, key: Option<&str>) -> Option<String> {
    use sha2::{Digest, Sha256};
    let key = key.filter(|key| !key.is_empty())?;
    let mut digest = Sha256::new();
    digest.update(route);
    digest.update(key);
    Some(format!("{:x}", digest.finalize()))
}

#[cfg(test)]
#[test]
fn file_grant_route_is_account_bound() {
    let original = grant_route("route", Some("first credential"));
    assert_ne!(original, grant_route("route", Some("second credential")));
    assert_ne!(original, grant_route("other", Some("first credential")));
    assert!(grant_route("route", None).is_none());
}

#[cfg(test)]
#[test]
fn approval_restores_only_the_original_gateway_model_and_grant() {
    let config = SubagentModelConfig::default();
    let saved = ModelChoice {
        managed_default: true,
        model: Some("named".into()),
        api_key: Some("test-key".into()),
        ..Default::default()
    };
    let checkpoint = |choice: &ModelChoice| {
        let route = route_key(choice, &config);
        Checkpoint {
            budget: Budget::from_config(&Default::default()),
            grant_route: grant_route(&route, choice.api_key.as_deref()),
            route,
            deferred: false,
            progress: vec![],
            results: vec![],
            volatile: vec![],
        }
    };
    let named = checkpoint(&saved);
    let fallback = checkpoint(&ModelChoice {
        model: Some(String::new()),
        ..saved.clone()
    });
    assert_eq!(
        named.restore_choice(saved.clone(), &config).unwrap().model,
        saved.model
    );
    assert_eq!(
        fallback
            .restore_choice(saved.clone(), &config)
            .unwrap()
            .model
            .as_deref(),
        Some("")
    );
    for changed in [
        ModelChoice {
            managed_default: false,
            ..saved.clone()
        },
        ModelChoice {
            api_key: Some("rotated".into()),
            ..saved.clone()
        },
        ModelChoice {
            thinking: Some("high".into()),
            ..saved.clone()
        },
    ] {
        assert!(fallback.restore_choice(changed, &config).is_err());
    }
    let changed = ModelChoice {
        model: Some("changed".into()),
        ..saved
    };
    assert!(named.restore_choice(changed, &config).is_err());
}

#[derive(Clone)]
pub(crate) struct Delivery {
    owner: Arc<SubagentManager>,
    copy_queue: Arc<tokio::sync::Mutex<()>>,
    pub(crate) access: Option<Arc<exec::TaskAccess>>,
    id: String,
    live: Option<(Arc<TaskState>, Arc<Notify>)>,
    request: Option<Request>,
    pub(crate) call_id: Option<String>,
    route: String,
    grant_route: Option<String>,
}

impl Delivery {
    pub(super) fn live(
        owner: Arc<SubagentManager>,
        task: Arc<TaskState>,
        suspend: Arc<Notify>,
        route: String,
        api_key: Option<&str>,
    ) -> Self {
        Self {
            owner,
            copy_queue: Arc::default(),
            access: Some(Arc::new(exec::TaskAccess::default())),
            id: task.task_id.clone(),
            live: Some((task, suspend)),
            request: None,
            call_id: None,
            grant_route: grant_route(&route, api_key),
            route,
        }
    }

    pub(crate) fn device_task(&self, scene: Option<&str>) -> Option<&Arc<TaskState>> {
        let (task, _) = self.live.as_ref()?;
        (scene.is_some() && task.scene_id.as_deref() == scene && !task.is_cancelled()).then_some(task)
    }

    pub(crate) fn task_id(&self) -> &str {
        &self.id
    }

    // An explicit task folder may cover the first requested file. The
    // approved location is selected only after the directory review.
    pub(crate) fn project(&self, store: &Store, target: Option<&Path>) -> Result<Option<PathBuf>> {
        let (Some(access), Some((task, _))) = (&self.access, &self.live) else { return Ok(None) };
        if !cfg!(any(windows, target_os = "macos")) || !self.owner.handler().is_desktop()
            || task.scene_id.is_none() || self.owner.workspace_root().canonicalize()? != task.workdir {
            return Ok(None);
        }
        let selected = access.directory.current(store, target)?;
        if let Some(path) = &selected {
            if !target.is_some_and(|dir| dir.is_dir() && path.starts_with(dir) && path != dir) {
                return Ok(selected);
            }
        }
        let proposed = match target {
            Some(path) if path.is_absolute() => exec::ProjectDirectory::proposal(path, &task.brief)
                .map(Path::canonicalize).transpose()?,
            _ => exec::ProjectDirectory::task_folder(&task.brief),
        };
        if let Some(path) = proposed {
            if !path.starts_with(&task.workdir) && !task.workdir.starts_with(&path)
                && store.project_candidate(&path)? {
                return Ok(Some(path));
            }
        }
        Ok(None)
    }

    pub(crate) async fn check_workspace(&self, store: &Store) -> Result<()> {
        let book = self.owner.ledger.lock().await;
        let row = book.task(&self.id).context("Unknown task")?;
        anyhow::ensure!(
            row.status() == LedgerTaskStatus::Running && !row.paused_for_move,
            "Task stopped"
        );
        if let Some((task, _)) = &self.live {
            anyhow::ensure!(row.permission_subject.as_deref() == Some(store.subject())
                && row.scene_id == task.scene_id && !task.is_cancelled(), "Task owner changed");
        }
        if let Some(object) = &row.moved_directory {
            anyhow::ensure!(
                row.permission_subject.as_deref() == Some(store.subject()),
                "Task owner changed"
            );
            store.task_directory(Path::new(&row.workdir), object, None)?;
        }
        Ok(())
    }

    pub(crate) async fn request_file(
        &self,
        store: &Store,
        target: &Path,
        args: Value,
        existing: Option<crate::permissions::Existing>,
    ) -> Result<Value> {
        // Capture the parent after earlier copies have finished creating it.
        let _copy = if existing.as_ref().is_some_and(|file| file.destination.is_some()) {
            Some(self.copy_queue.lock().await)
        } else { None };
        let (mut req, ask) = self
            .prepare_file(store, target, args, existing, None)
            .await?;
        let mut step = FileStep::new(&req);
        let denied = if ask {
            let Some((answers, revision)) = self.live_review(store, &[&req]).await? else {
                return self.suspend().await;
            };
            req.revision = revision;
            answers[0] == Answer::Deny
        } else {
            false
        };
        let result = if denied {
            step.outcome = Outcome::Denied;
            Err(anyhow::anyhow!(
                "File operation denied for this task. Do not ask again."
            ))
        } else {
            if store.defer_collision(&req)? {
                return self.suspend().await;
            }
            let result = self.clone().execute(store, req).await;
            if !matches!(&result, Ok(value) if value["isError"] != true) {
                step.outcome = Outcome::Unverified;
            }
            result
        };
        let mut book = self.owner.ledger.lock().await;
        if let Some(checkpoint) = book
            .tasks
            .iter_mut()
            .find(|r| r.task_id == self.id)
            .and_then(|r| r.checkpoint.as_mut())
        {
            checkpoint.progress.push(step);
            book.save()?;
        }
        result
    }

    async fn suspend(&self) -> Result<Value> {
        self.live
            .as_ref()
            .context("Missing originating task")?
            .1
            .notify_one();
        std::future::pending().await
    }

    async fn prepare_file(
        &self,
        store: &Store,
        target: &Path,
        mut args: Value,
        existing: Option<crate::permissions::Existing>,
        batch: Option<&str>,
    ) -> Result<(Request, bool)> {
        let (task, _) = self.live.as_ref().context("Missing originating task")?;
        args["path"] = json!(target);
        if existing.is_none() {
            args.as_object_mut()
                .context("Missing file arguments")?
                .retain(|k, _| {
                    matches!(
                        k.as_str(),
                        "path" | "content" | "encoding" | "unescape" | "append"
                    )
                });
            args["create_only"] = json!(true);
            file::validate_creation(&args, self.owner.portal_config.security.max_file_size)?;
        }
        let expires = (task.budget.timeout_secs > 0).then(|| {
            ledger::now_ms().saturating_add(
                task.budget
                    .timeout_secs
                    .saturating_mul(1000)
                    .saturating_sub(task.started_at.elapsed().as_millis() as u64),
            )
        });
        // Keep sensitive reads and protected writes on the explicit approval path.
        let mut config = self.owner.portal_config.clone();
        let mut project = self.project(store, Some(target))?.filter(|dir| target.starts_with(dir));
        if let Some(folder) = store.configured_folder(target)? {
            if !task.workdir.starts_with(&folder)
                && project.as_ref().is_none_or(|root| !root.starts_with(&folder)) {
                project = Some(folder);
            }
        }
        config.security.workspace_root = project.clone().unwrap_or_else(|| task.workdir.clone());
        config.security.permission_mode = crate::config::PermissionMode::Supervised;
        let reusable = match existing.as_ref().map(|e| e.tool.as_str()) {
            None | Some("portal_file_write" | "portal_file_edit") => file::authorize_write(&config, target).is_ok(),
            _ => !file::sensitive_read(&config, target)?,
        };
        {
            let mut book = self.owner.ledger.lock().await;
            anyhow::ensure!(
                !task.is_cancelled()
                    && book
                        .task(&self.id)
                        .is_some_and(|r| r.status() == LedgerTaskStatus::Running),
                "Task stopped"
            );
            let row = book
                .tasks
                .iter_mut()
                .find(|r| r.task_id == self.id)
                .context("Unknown task")?;
            anyhow::ensure!(row.belongs_to(Some(store.subject())), "Task owner changed");
            if row.native_session && row.checkpoint.is_none() && self.call_id.is_some() {
                row.checkpoint = Some(Checkpoint {
                    budget: task.budget,
                    route: self.route.clone(),
                    grant_route: self.grant_route.clone(),
                    deferred: row.callback == Some(LedgerCallbackState::Suppressed),
                    progress: vec![],
                    results: vec![],
                    volatile: vec![],
                });
                book.save()?;
            }
            let (mut req, ask) = store.prepare(
                &self.id,
                self.grant_route.as_deref().filter(|_| reusable),
                self.call_id.clone(),
                batch,
                existing,
                &task.workdir,
                target,
                expires,
                args,
            )?;
            req.task_access = self.access.clone();
            if reusable && req.destination().is_none() {
                req.project = project;
            }
            Ok((req, ask))
        }
    }

    async fn live_review(
        &self,
        store: &Store,
        requests: &[&Request],
    ) -> Result<Option<(Vec<Answer>, i64)>> {
        let (task, _) = self.live.as_ref().context("Missing originating task")?;
        let answers = review_files(
            self.owner.handler().as_ref(),
            store,
            requests,
            task.scene_id.as_deref(),
        )
        .await;
        if let Err(error) = &answers {
            warn!(task_id=%self.id, count=requests.len(), reason=crate::tools::failure_kind(&error.to_string()),
                "File approval interrupted; leaving requests pending");
        }
        if let Ok(answers) = answers {
            let book = self.owner.ledger.lock().await;
            anyhow::ensure!(
                !task.is_cancelled()
                    && book
                        .task(&self.id)
                        .is_some_and(|row| row.status() == LedgerTaskStatus::Running
                            && row.permission_subject.as_deref() == Some(store.subject())),
                "Task stopped"
            );
            let decisions: Vec<_> = requests
                .iter()
                .copied()
                .zip(answers.iter().copied())
                .collect();
            match store.answer_many(&decisions) {
                Ok(revision) => return Ok(Some((answers, revision))),
                Err(error) => {
                    warn!(%error,"Cannot record file decisions. Leaving requests pending")
                }
            }
        }
        for req in requests {
            store.defer_collision(req)?;
        }
        // Closing or losing the dialog must not feed Pi an artificial failure.
        Ok(None)
    }

    pub(super) async fn request_files(&self, store: &Store, calls: &[Value]) -> Result<Value> {
        use crate::permissions::{Existing, Impact};
        use crate::tools::security;
        let (task, _) = self.live.as_ref().context("Missing originating task")?;
        let mut config = self.owner.portal_config.clone();
        config.security.workspace_root = self.project(store, None)?.unwrap_or_else(|| task.workdir.clone());
        if config.security.permission_mode == crate::config::PermissionMode::FullAccess {
            config.security.permission_mode = crate::config::PermissionMode::Supervised;
        }
        let mut ids = HashSet::new();
        for call in calls {
            let id = call["callId"].as_str().context("Missing tool call ID")?;
            anyhow::ensure!(
                !id.is_empty()
                    && id.len() <= 256
                    && ids.insert(id)
                    && call["arguments"].is_object(),
                "Invalid file call"
            );
        }
        let batch = uuid::Uuid::new_v4().to_string();
        let mut results = vec![Value::Null; calls.len()];
        let mut prepared = Vec::new();
        let mut steps = vec![None; calls.len()];
        let failure =
            |message: String| json!({"isError":true,"content":[{"type":"text","text":message}]});
        for (index, call) in calls.iter().enumerate() {
            let result: Result<_> = async {
                let tool = call["tool"].as_str().context("Missing tool")?;
                anyhow::ensure!(
                    super::tool_bridge::BATCH_FILES.contains(&tool)
                        && if tool == "portal_search" {
                            config.tools.search
                        } else {
                            config.tools.file
                        },
                    "Unsupported or disabled file tool"
                );
                let args = call["arguments"].clone();
                let plan = security::plan(&config, tool, &args, true)?;
                anyhow::ensure!(
                    plan.decision != security::Decision::Deny,
                    "File operation prohibited"
                );
                let target = plan.file.context("Missing reviewed path")?;
                store.check_path(&target)?;
                let existing = if plan.create_only {
                    None
                } else {
                    Some(Existing::capture(tool, &target, None, plan.impact)?)
                };
                let mut delivery = self.clone();
                delivery.call_id = call["callId"].as_str().map(str::to_owned);
                delivery
                    .prepare_file(store, &target, args, existing, Some(&batch))
                    .await
            }
            .await;
            match result {
                Ok((req, ask)) => prepared.push((index, req, ask)),
                Err(error) => {
                    results[index] = failure(error.to_string());
                    if let Some(name) = call["arguments"]["path"]
                        .as_str()
                        .and_then(|path| Path::new(path).file_name())
                    {
                        steps[index] = Some(FileStep {
                            id: format!("{batch}-{index}"),
                            name: name.to_string_lossy().into_owned(),
                            outcome: Outcome::Blocked,
                        });
                    }
                }
            }
        }
        // A batch may list a subfolder before reading files at the project
        // root. Propose only a folder that directly contains a requested file,
        // never an inferred common ancestor. Approval still precedes use.
        let outside: Vec<_> = prepared.iter().map(|(_, req, _)| req)
            .filter(|req| !req.target.starts_with(&task.workdir) && req.project_read())
            .collect();
        if outside.len() > 1 {
            let root = outside.iter().filter_map(|req| if req.target.is_dir() {
                Some(req.target.as_path())
            } else { req.target.parent() }).find(|dir| outside.iter().all(|req| req.target.starts_with(dir)));
            if let Some(project) = root.map(|dir| self.project(store, Some(dir))).transpose()?.flatten() {
                for (_, req, _) in &mut prepared {
                    if req.target.starts_with(&project) && req.project_read() {
                        req.project = Some(project.clone());
                    }
                }
            }
        }
        let missing: Vec<_> = prepared
            .iter()
            .filter(|(_, req, ask)| *ask && req.impact() != Impact::ProtectedReplace)
            .map(|(_, req, _)| req)
            .collect();
        let mut parked = false;
        if !missing.is_empty() {
            if let Some((answers, revision)) = self.live_review(store, &missing).await? {
                for (_, req, _) in &mut prepared { req.revision = revision; }
                // Denials are already committed, even if a subsequent replacement is deferred.
                for ((index, req, _), answer) in prepared
                    .iter()
                    .filter(|(_, req, ask)| *ask && req.impact() != Impact::ProtectedReplace)
                    .zip(answers)
                {
                    if answer == Answer::Deny {
                        let mut step = FileStep::new(req);
                        step.outcome = Outcome::Denied;
                        steps[*index] = Some(step);
                        results[*index] = failure(
                            "File operation denied for this task. Do not ask again.".into(),
                        );
                    }
                }
            } else {
                parked = true;
            }
        }
        for (index, req, ask) in prepared {
            if parked || steps[index].is_some() {
                continue;
            }
            let mut step = FileStep::new(&req);
            if ask && req.impact() == Impact::ProtectedReplace {
                let Some((answers, _)) = self.live_review(store, &[&req]).await? else {
                    break;
                };
                if answers[0] == Answer::Deny {
                    step.outcome = Outcome::Denied;
                    steps[index] = Some(step);
                    results[index] =
                        failure("File operation denied for this task. Do not ask again.".into());
                    continue;
                }
            }
            if store.defer_collision(&req)? {
                // Keep executing independent siblings in this batch.
                continue;
            }
            results[index] = self
                .clone()
                .execute(store, req)
                .await
                .unwrap_or_else(|error| failure(error.to_string()));
            if results[index]["isError"] == true {
                step.outcome = Outcome::Unverified;
            }
            steps[index] = Some(step);
        }
        let suspended = results.iter().any(Value::is_null);
        for (index, value) in results.iter().enumerate().filter(|(_, v)| v["isError"] == true) {
            warn!(task_id=%self.id, %batch, index, tool=calls[index]["tool"].as_str().unwrap_or("unknown"),
                reason=crate::tools::failure_kind(value["content"][0]["text"].as_str().unwrap_or_default()),
                "Task file operation failed");
        }
        let mut book = self.owner.ledger.lock().await;
        if let Some(checkpoint) = book
            .tasks
            .iter_mut()
            .find(|r| r.task_id == self.id)
            .and_then(|row| row.checkpoint.as_mut())
        {
            for ((call, value), step) in calls.iter().zip(&results).zip(steps) {
                if value.is_null() {
                    continue;
                }
                if suspended {
                    checkpoint.record_file(
                        call["callId"].as_str().context("Missing call")?,
                        call["tool"].as_str().context("Missing tool")?,
                        step,
                        value,
                    );
                } else {
                    checkpoint.progress.extend(step);
                }
            }
            book.save()?;
        }
        drop(book);
        if suspended {
            return self.suspend().await;
        }
        Ok(Value::Array(results))
    }

    async fn execute(mut self, store: &Store, req: Request) -> Result<Value> {
        self.request = Some(req);
        let req = self.request.as_ref().unwrap();
        let result = self.execute_reviewed(store, req).await;
        if let Err(error) = &result {
            warn!(task_id=%self.id, request_id=%req.id, tool=req.tool(), resumed=self.live.is_none(),
                reason=crate::tools::failure_kind(&error.to_string()), "Reviewed file operation failed");
            // A precondition can fail before claim. Never retire an attempt whose
            // effects are uncertain or leave a rejected edit queued for restart.
            store.fail_unclaimed(req)?;
        }
        result
    }

    async fn execute_reviewed(&self, store: &Store, req: &Request) -> Result<Value> {
        let mut config = self.owner.portal_config.clone();
        let search = req.tool() == "portal_search";
        let read = req.impact() == crate::permissions::Impact::Read && req.destination().is_none();
        anyhow::ensure!(
            if search {
                config.tools.search
            } else {
                config.tools.file
            },
            "Tool disabled"
        );
        anyhow::ensure!(
            read || config.security.permission_mode != crate::config::PermissionMode::ReadOnly,
            "File changes disabled"
        );
        config.security.workspace_root = req.sandbox_root().to_owned();
        let mode = store.access_mode();
        let full = mode.full && req.impact() != crate::permissions::Impact::ProtectedReplace;
        config.security.permission_mode = if full { crate::config::PermissionMode::FullAccess }
            else { crate::config::PermissionMode::Supervised };
        config.security.approved_file = Some(req.target.clone());
        let reviewed = file::ReviewedTarget::capture(&req.target, req.existing.is_none())?;
        req.verify()?;
        let args = req.arguments.clone();
        let commit = file::Commit {
            shared: req.sandbox_grant.get().map(|(_, id)| store.watch_sandbox(id)),
            delivery: Some(self),
            scope: Some((store, req.revision)),
            mode_revision: req.mode_revision.or(Some(mode.revision)),
            chat: None,
        };
        if req.existing.is_none() {
            return file::write_content(&config, args, &commit, Some(reviewed)).await;
        }
        if let Some(destination) = req.destination() {
            anyhow::ensure!(req.tool() == "portal_file_copy", "Invalid file operation");
            let dest = file::ReviewedTarget::capture(destination, true)?;
            return file::copy(&config, args, Some(destination), Some(&dest), &commit).await;
        }
        if read {
            self.claim_existing().await?;
        }
        let result = match req.tool() {
            "portal_file_read" | "portal_file_list" | "portal_search" =>
                commit.read(&config, req.tool(), args).await,
            "portal_file_write" => {
                file::write_content(&config, args, &commit, Some(reviewed)).await
            }
            "portal_file_edit" => {
                file::edit_content(&config, args, Some(reviewed), &commit).await
            }
            _ => anyhow::bail!("Unsupported file operation"),
        };
        // A borrowed chat grant is owned by Desktop, outside the SQLite
        // resource revision. Recheck before delivering any data to Pi.
        let result = if read && result.is_ok() {
            self.verify_shared(req).await.and(result)
        } else { result };
        if result.is_ok() || read {
            store.finish(req, result.is_ok())?;
            if !read {
                self.owner
                    .ledger
                    .lock()
                    .await
                    .set_mutation(&req.task, &req.id, false)?;
            }
        }
        result
    }

    pub(crate) async fn claim_existing(&self) -> Result<()> {
        let Some(req) = &self.request else {
            return Ok(());
        };
        self.verify_shared(req).await?;
        let mut book = self.owner.ledger.lock().await;
        let status = book
            .task(&self.id)
            .context("Missing original task")?
            .status();
        let active = match &self.live {
            Some((task, _)) => !task.is_cancelled() && status == LedgerTaskStatus::Running,
            None => status == LedgerTaskStatus::WaitingApproval,
        };
        anyhow::ensure!(
            active && !self.owner.shutting_down.load(Ordering::SeqCst),
            "Original task stopped"
        );
        let handler = self.owner.handler();
        let store = handler.permissions().context("Missing permission store")?;
        if req.impact() == crate::permissions::Impact::Read {
            return store.claim(req);
        }
        book.set_mutation(&req.task, &req.id, true)?;
        if let Err(error) = store.claim(req) {
            book.set_mutation(&req.task, &req.id, false)?;
            return Err(error);
        }
        Ok(())
    }

    pub(crate) async fn begin(&self, path: &Path, sha256: String) -> Result<()> {
        if let Some(req) = &self.request {
            self.verify_shared(req).await?;
        }
        let mut ledger = self.owner.ledger.lock().await;
        let active = if let Some((task, _)) = &self.live {
            !task.is_cancelled()
                && ledger
                    .task(&self.id)
                    .is_some_and(|r| r.status() == LedgerTaskStatus::Running)
        } else {
            ledger
                .task(&self.id)
                .is_some_and(|r| r.status() == LedgerTaskStatus::WaitingApproval)
        };
        anyhow::ensure!(
            active && !self.owner.shutting_down.load(Ordering::SeqCst),
            "Task stopped before file creation"
        );
        ledger.begin_creation(&self.id, path, sha256)?;
        if let Some(req) = &self.request {
            let handler = self.owner.handler();
            let store = handler
                .permissions()
                .context("Managed permissions unavailable")?;
            if let Err(err) = store.claim(req) {
                ledger.finish_creation(&self.id, path, false)?;
                return Err(err);
            }
        }
        Ok(())
    }

    async fn verify_shared(&self, req: &Request) -> Result<()> {
        let Some((scene, grant)) = req.sandbox_grant.get() else { return Ok(()) };
        let handler = self.owner.handler();
        let store = handler.permissions().context("Missing managed account")?;
        let current = shared_file_grant(handler.as_ref(), store, req, scene, Some(grant)).await?;
        anyhow::ensure!(current.as_ref() == Some(grant), "Shared sandbox authorization changed");
        let book = self.owner.ledger.lock().await;
        anyhow::ensure!(book.task(&req.task).is_some_and(|row|
            row.scene_id.as_ref() == Some(scene) && row.permission_subject.as_deref() == Some(store.subject())
            && !row.paused_for_move && Path::new(&row.workdir).canonicalize().ok().as_ref() == Some(&req.workspace)
        ), "Task scope changed");
        Ok(())
    }

    pub(crate) async fn finish(&self, path: &Path, created: bool) -> Result<()> {
        let mut ledger = self.owner.ledger.lock().await;
        if let Some(req) = &self.request {
            self.owner
                .handler()
                .permissions()
                .context("Missing permission store")?
                .finish(req, created)?;
        }
        ledger.finish_creation(&self.id, path, created)
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CopyDecision {
    number: u32,
    save: bool,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FileDecision {
    id: String,
    choice: Answer,
}

fn file_sandbox(store: &Store, req: &Request, directory: &Path) -> Result<Value> {
    let mut boundary = exec::sandbox_boundary(req.sandbox_root(), directory)?;
    if store.folder_upgrade(req.sandbox_root())?.is_some() {
        boundary["upgradeRead"] = json!(true);
    }
    Ok(exec::task_sandbox(store, &req.task, &boundary))
}

// The task's workdir is the sandbox root. A narrower grant made from a
// file card can only cover the same immediate file directory.
async fn shared_file_grant(
    handler: &dyn ClientHandler,
    store: &Store,
    req: &Request,
    scene: &str,
    expected: Option<&str>,
) -> Result<Option<String>> {
    if !handler.is_desktop() || !cfg!(any(windows, target_os = "macos")) || !req.shareable(store)? {
        return Ok(None);
    }
    let root = file_sandbox(store, req, req.sandbox_root())?;
    let grant = exec::task_grant(handler, &root, Some(scene), store, req.task_access.as_deref(), &req.workspace).await?;
    // A later root decision in the same batch must not displace the exact
    // narrower grant already borrowed by a sibling. Still recheck revocation.
    if grant.is_some() && (expected.is_none() || grant.as_deref() == expected) { return Ok(grant); }
    let folder = if req.target.is_dir() { Some(req.target.as_path()) } else { req.target.parent() };
    if let Some(dir) = folder.filter(|dir| *dir != req.sandbox_root() && dir.is_dir()) {
        return exec::task_grant(handler, &file_sandbox(store, req, dir)?, Some(scene), store, req.task_access.as_deref(), &req.workspace).await;
    }
    Ok(None)
}

async fn review_files(
    handler: &dyn ClientHandler,
    store: &Store,
    requests: &[&Request],
    scene: Option<&str>,
) -> Result<Vec<Answer>> {
    let mut answers = vec![Answer::Once; requests.len()];
    let mut pending = Vec::new();
    let local = scene.filter(|s| !s.is_empty() && handler.is_desktop() && cfg!(any(windows, target_os = "macos")));
    for (index, &req) in requests.iter().enumerate() {
        req.verify()?;
        if !store.needs_review(req)? { continue; }
        let mut shareable = false;
        if let Some(scene) = local {
            if let Some(id) = shared_file_grant(handler, store, req, scene, None).await? {
                req.sandbox_grant.set((scene.to_owned(), id)).map_err(|_| anyhow::anyhow!("Duplicate decision"))?;
                continue;
            }
            shareable = req.shareable(store)?;
        }
        pending.push((index, req, shareable));
    }
    // A sensitive operation must not change the scope of its neighbours.
    while let Some(&(_, first, eligible)) = pending.first() {
        let mut items = Vec::new();
        let mut payload = String::new();
        let mut shared = eligible;
        let root = first.sandbox_root();
        for (_, req, can_share) in &pending {
            if req.sandbox_root() != root || *can_share != eligible { break; }
            let mut item: Value = serde_json::from_str(&req.prompt()?)?;
            item.as_object_mut().unwrap().retain(|key, _| matches!(key.as_str(),
                "requestId" | "tool" | "arguments" | "target" | "rememberPath" | "destination"));
            items.push(item);
            let mut next = json!({"taskId":first.task,"workspace":first.workspace,"revision":first.revision,"items":items,
                "resumed":first.task_access.is_none()});
            if shared {
                next["workspace"] = json!(root);
                next["taskSandbox"] = file_sandbox(store, first, root)?;
            }
            let next = next.to_string();
            if next.len() > crate::tools::APPROVAL_LIMIT {
                items.pop();
                break;
            }
            payload = next;
        }
        if items.len() < 2 {
            payload = first.prompt()?;
            if shared {
                let mut value: Value = serde_json::from_str(&payload)?;
                value["workspace"] = json!(root);
                value["taskSandbox"] = file_sandbox(store, first, root)?;
                let expanded = value.to_string();
                shared = expanded.len() <= crate::tools::APPROVAL_LIMIT;
                if shared { payload = expanded; }
            }
        }
        let review = async { Ok::<_, anyhow::Error>(match (&first.task_access, shared) {
            (Some(access), true) => {
                let task = serde_json::from_str::<Value>(&payload)?["taskSandbox"].clone();
                access.review(handler, store, &task, &first.workspace, &payload, scene, false).await?
            },
            _ => handler.handle_client_command("security-approve", &payload, scene).await?,
        }) };
        let count = items.len().max(1);
        let reply = review.await?;
        if shared && reply == "allow-folder" {
            let shown: Value = serde_json::from_str(&payload)?;
            let boundary = &shown["taskSandbox"]["boundary"];
            anyhow::ensure!(boundary["upgradeRead"] == true
                && boundary["rootObject"] == crate::permissions::identity(root)?, "Folder changed");
            for (index, _, _) in pending.drain(..count) { answers[index] = Answer::UpgradeFolder; }
        } else if shared && uuid::Uuid::parse_str(&reply).is_ok() {
            for (_, req, _) in pending.drain(..items.len().max(1)) {
                req.sandbox_grant.set((local.context("Missing task scene")?.to_owned(), reply.clone()))
                    .map_err(|_| anyhow::anyhow!("Duplicate decision"))?;
            }
        } else if shared && matches!(reply.as_str(), "allow-task" | "deny") {
            for (index, _, _) in pending.drain(..items.len().max(1)) {
                answers[index] = if reply == "deny" { Answer::Deny } else { Answer::Once };
            }
        } else if items.len() < 2 {
            let (index, _, _) = pending.remove(0);
            answers[index] = match reply.as_str() {
                "allow-once" => Answer::Once,
                "allow-always" => Answer::Always,
                "deny" => Answer::Deny,
                _ => anyhow::bail!("Approval unavailable"),
            };
        } else {
            let choices: Vec<FileDecision> = serde_json::from_str(&reply)?;
            anyhow::ensure!(choices.len() == items.len(), "Incomplete file decisions");
            for ((index, req, _), decision) in pending.drain(..items.len()).zip(choices) {
                anyhow::ensure!(decision.id == req.id, "Approval list changed");
                answers[index] = decision.choice;
            }
        }
    }
    Ok(answers)
}

impl SubagentManager {
    pub(super) fn handler(&self) -> Arc<dyn ClientHandler> {
        self.approval_handler
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(super) async fn park_if_waiting(&self, task: &TaskState, session: &SessionState) -> bool {
        let handler = self.handler();
        let Some(store) = handler.permissions() else {
            return false;
        };
        let inner = task.inner.lock().await;
        let mut book = self.ledger.lock().await;
        if task.is_cancelled()
            || book
                .task(&task.task_id)
                .is_some_and(TaskRecord::unverified_creation)
        {
            let _ = store.cancel(&task.task_id);
            return false;
        }
        if matches!(store.has_waiting(&task.task_id), Ok(false)) {
            return false;
        }
        if let Some(row) = book.tasks.iter_mut().find(|r| r.task_id == task.task_id) {
            row.status = Some(LedgerTaskStatus::WaitingApproval);
            row.callback = Some(LedgerCallbackState::Suppressed);
        }
        book.save_lossy();
        drop(book);
        drop(inner);
        self.tasks.lock().await.remove(&task.task_id);
        let mut state = session.inner.lock().await;
        if state.busy_task.as_deref() == Some(&task.task_id) {
            state.busy_task = None;
        }
        true
    }

    pub(super) async fn restore_waiting(self: &Arc<Self>) {
        let handler = self.handler();
        let Some(store) = handler.permissions() else {
            return;
        };
        let Ok(rows) = store.waiting() else {
            warn!("Cannot restore permission requests");
            return;
        };
        let mut book = self.ledger.lock().await;
        let mut changed = false;
        for row in &mut book.tasks {
            if !row.status().is_open() || !row.belongs_to(Some(store.subject())) {
                continue;
            }
            if !self.config.enabled
                || self
                    .config
                    .desktop_disabled_at
                    .is_some_and(|at| row.created_ms <= at)
            {
                if let Err(error) = store.cancel(&row.task_id) {
                    warn!(%error, "Cannot close a revoked executor request");
                }
                // Normal restart handling will interrupt the old run, preserving receipts.
                row.status = Some(LedgerTaskStatus::Running);
                row.checkpoint = None;
                changed = true;
                continue;
            }
            if !row.unverified_creation() && rows.iter().any(|(r, _)| r.task == row.task_id) {
                row.status = Some(LedgerTaskStatus::WaitingApproval);
                row.callback = Some(LedgerCallbackState::Suppressed);
                changed = true;
            } else if row.status() == LedgerTaskStatus::WaitingApproval
                && row.checkpoint.as_ref().is_none_or(|c| c.results.is_empty())
            {
                row.status = Some(LedgerTaskStatus::Running);
                changed = true;
            }
        }
        if changed {
            book.save_lossy();
        }
    }

    pub(super) async fn resume_ready(self: &Arc<Self>) {
        if !self.config.enabled {
            return;
        }
        let handler = self.handler();
        let Some(store) = handler.permissions() else {
            return;
        };
        let Ok(rows) = store.waiting() else { return };
        let book = self.ledger.lock().await;
        for row in &book.tasks {
            if row.status() == LedgerTaskStatus::WaitingApproval
                && row.permission_subject.as_deref() == Some(store.subject())
                && row
                    .checkpoint
                    .as_ref()
                    .is_some_and(|state| !state.results.is_empty())
                && !rows.iter().any(|(req, _)| req.task == row.task_id)
            {
                self.schedule_checkpoint(row.task_id.clone());
            }
        }
        // Requeue unsubmitted grants. Attempts and expired confirmations
        // never qualify for automatic submission.
        for (req, approved) in rows {
            if approved
                && req.batch.is_none()
                && req.copy_number.is_none()
                && req.impact() != crate::permissions::Impact::ProtectedReplace
                && book.task(&req.task).is_some_and(|r| {
                    r.status() == LedgerTaskStatus::WaitingApproval
                        && !r.unverified_creation()
                        && r.permission_subject.as_deref() == Some(store.subject())
                })
            {
                let owner = self.clone();
                tokio::spawn(async move {
                    if let Err(error) = owner.resume_file(&req.id, req.revision, None).await {
                        warn!(task_id=%req.task,%error,"File operation needs review");
                    }
                });
            }
        }
    }

    fn schedule_checkpoint(self: &Arc<Self>, id: String) {
        let owner = self.clone();
        tokio::spawn(async move {
            if let Err(error) = owner.restore_task(&id).await {
                warn!(task_id=%id,%error,"Cannot continue the saved Pi session");
                let mut book = owner.ledger.lock().await;
                if book.task(&id).is_some_and(|r| {
                    r.status() == LedgerTaskStatus::WaitingApproval
                        && r.checkpoint
                            .as_ref()
                            .is_some_and(|c| !c.results.is_empty() || !c.volatile.is_empty())
                }) {
                    book.finish_task(&id,LedgerTaskStatus::Interrupted,0,0,Some("Could not verify the original Pi session or model. Check the saved results before continuing."));
                    book.save_lossy();
                    owner.task_finished.send_replace(());
                }
            }
        });
    }

    async fn restore_task(self: &Arc<Self>, id: &str) -> Result<()> {
        self.ensure_available()?;
        let permit = self.running.clone().acquire_owned().await?;
        let handler = self.handler();
        let store = handler.permissions().context("Missing managed account")?;
        let row = self
            .ledger
            .lock()
            .await
            .task(id)
            .cloned()
            .context("Missing task")?;
        anyhow::ensure!(
            row.status() == LedgerTaskStatus::WaitingApproval
                && row.permission_subject.as_deref() == Some(store.subject())
                && row.native_session
                && !row.unverified_creation()
                && self.uses_task_bridge()
                && self.daemon().has_builtin_runner(),
            "Original executor or task unavailable"
        );
        let mut checkpoint = row.checkpoint.context("Missing Pi checkpoint")?;
        checkpoint.restore_reads();
        let cwd = PathBuf::from(&row.workdir);
        let file = self
            .builtin_session_path(&row.session, &cwd, row.scene_id.as_deref())
            .filter(|p| p.is_file())
            .context("Missing session file")?;
        let key = row
            .scene_id
            .as_ref()
            .map(|s| format!("{s}/{}", row.session))
            .unwrap_or_else(|| row.session.clone());
        let _guard = self.begin_spawn(&key)?;
        let mut budget = checkpoint.budget;
        if budget.timeout_secs > 0 {
            let elapsed = ledger::now_ms()
                .saturating_sub(row.created_ms)
                .div_ceil(1000);
            budget.timeout_secs = budget.timeout_secs.saturating_sub(elapsed);
            anyhow::ensure!(budget.timeout_secs > 0, "Task deadline elapsed");
        }
        let req = SpawnRequest {
            session: row.session,
            scene_id: row.scene_id,
            workdir: Some(row.workdir),
            brief: row.brief_head,
            model: None,
            thinking: None,
            budget,
        };
        let profile = if self.config.inherit_model || row.model_selection.is_some() {
            self.desktop_model(true, row.model_selection.as_ref())
                .await?
        } else {
            None
        };
        let choice = checkpoint.restore_choice(
            profile.unwrap_or_else(|| self.model_choice(&req)),
            &self.model(),
        )?;
        let (session, _) = self
            .ensure_session(&Transport::Stdio, &key, &cwd, &req)
            .await?;
        let mut state = session.inner.lock().await;
        anyhow::ensure!(state.busy_task.is_none(), "Session in use");
        let mut book = self.ledger.lock().await;
        let row = book
            .tasks
            .iter_mut()
            .find(|r| r.task_id == id && r.status() == LedgerTaskStatus::WaitingApproval)
            .context("Decision expired or already resumed")?;
        anyhow::ensure!(
            !self.shutting_down.load(Ordering::SeqCst)
                && !store.has_waiting(id)?
                && !row.unverified_creation(),
            "Task no longer ready"
        );
        let recovery = json!({"task":id,"results":checkpoint.results});
        let previous = row.clone();
        checkpoint.results.clear();
        checkpoint.volatile.clear();
        let deferred = checkpoint.deferred;
        row.checkpoint = Some(checkpoint);
        row.status = Some(LedgerTaskStatus::Running);
        row.callback = if deferred {
            Some(LedgerCallbackState::Suppressed)
        } else {
            None
        };
        if let Err(error) = book.save() {
            *book.tasks.iter_mut().find(|r| r.task_id == id).unwrap() = previous;
            return Err(error);
        }
        let (input, rx) = mpsc::channel(8);
        let task = self
            .register_task(
                id.into(),
                &key,
                &req.brief,
                &cwd,
                &req,
                deferred,
                Some(input),
                Some(file),
                None,
            )
            .await;
        state.busy_task = Some(id.into());
        drop(book);
        drop(state);
        drop(_guard);
        self.clone()
            .run_task_stdio(
                session,
                task,
                String::new(),
                choice,
                vec![],
                Some(rx),
                permit,
                Some(recovery),
                None,
            )
            .await;
        Ok(())
    }

    // Pause just this execution, not its Work item. Wait for finalize to free
    // the slot before a running task becomes eligible for continuation.
    pub(super) async fn pause_for_move(&self, id: &str) -> Result<()> {
        let _guard = self.begin_spawn(&format!("review/{id}"))?;
        let handler = self.handler();
        let store = handler
            .permissions()
            .context("Managed permissions required")?;
        let task = self.tasks.lock().await.get(id).cloned();
        let inner = match &task {
            Some(task) => Some(task.inner.lock().await),
            None => None,
        };
        let mut book = self.ledger.lock().await;
        let row = book
            .tasks
            .iter_mut()
            .find(|r| r.task_id == id)
            .context("Unknown task")?;
        anyhow::ensure!(
            row.native_session
                && row.permission_subject.as_deref() == Some(store.subject())
                && !row.unverified_creation()
                && !row.paused_for_move,
            "Check the original task before moving it"
        );
        let waiting = row.status() == LedgerTaskStatus::WaitingApproval;
        anyhow::ensure!(
            waiting
                || (row.status() == LedgerTaskStatus::Running
                    && inner
                        .as_ref()
                        .is_some_and(|state| !state.status.is_finished())
                    && task.as_ref().is_some_and(|task| !task.is_cancelled())),
            "Run changed"
        );
        store.cancel(id)?;
        row.paused_for_move = true;
        if let Some(checkpoint) = row.checkpoint.as_mut() {
            checkpoint.results.clear();
            checkpoint.volatile.clear();
        }
        if waiting {
            book.finish_task(id, LedgerTaskStatus::Interrupted, 0, 0, None);
            book.save()?;
            self.task_finished.send_replace(());
        } else if let Some(task) = &task {
            task.cancelled.store(true, Ordering::SeqCst);
            task.cancel_signal.notify_waiters();
        }
        Ok(())
    }

    pub(super) async fn cancel_waiting(&self, task: &str) -> Result<bool> {
        let mut book = self.ledger.lock().await;
        if !book
            .task(task)
            .is_some_and(|r| r.status() == LedgerTaskStatus::WaitingApproval)
        {
            return Ok(false);
        }
        let handler = self.handler();
        let store = handler.permissions().context("Missing permission store")?;
        let row = book.task(task).context("Unknown task")?;
        anyhow::ensure!(
            row.permission_subject.as_deref() == Some(store.subject())
                && !row.unverified_creation(),
            "Task unavailable or file already in flight"
        );
        store.cancel(task)?;
        book.finish_task(task, LedgerTaskStatus::Cancelled, 0, 0, None);
        book.save()?;
        self.task_finished.send_replace(());
        Ok(true)
    }

    // Expiry never counts as a user denial. Only finish parked tasks, never
    // change the status of a running worker or a submission with no receipt.
    pub(super) async fn waiting_files(&self, store: &Store) -> Result<Value> {
        // Never hold the task ledger across a call to Desktop. This is only
        // a preview: resume_file resolves the permission again before use.
        let handler = self.handler();
        let pending = store.waiting()?;
        let mut covered = HashSet::new();
        for (req, approved) in &pending {
            if *approved || !matches!(store.needs_review(req), Ok(true)) || req.verify().is_err() {
                continue;
            }
            let scene = self.ledger.lock().await.task(&req.task).filter(|row| {
                row.status() == LedgerTaskStatus::WaitingApproval
                    && !row.unverified_creation()
                    && row.permission_subject.as_deref() == Some(store.subject())
                    && Path::new(&row.workdir).canonicalize().ok().as_ref() == Some(&req.workspace)
            }).and_then(|row| row.scene_id.clone());
            if let Some(scene) = scene {
                if let Ok(Some(_)) = shared_file_grant(handler.as_ref(), store, req, &scene, None).await {
                    covered.insert(req.id.clone());
                }
            }
        }
        let mut book = self.ledger.lock().await;
        let mut groups: Vec<(Request, bool, usize)> = Vec::new();
        let mut expired = false;
        for (req, approved) in pending {
            let Some(row) = book.task(&req.task).filter(|r| {
                r.status() == LedgerTaskStatus::WaitingApproval
                    && r.permission_subject.as_deref() == Some(store.subject())
                    && !r.unverified_creation()
            }) else {
                continue;
            };
            if req.expires.is_some_and(|limit| limit <= ledger::now_ms()) {
                let (turns, tokens) = (row.turns, row.tokens_total);
                store.cancel(&req.task)?;
                book.finish_task(&req.task, LedgerTaskStatus::Timeout, turns, tokens, None);
                expired = true;
                continue;
            }
            // Settings may now cover a pending step. Viewing it never commits the decision.
            let approved = approved || covered.contains(&req.id)
                || (req.copy_number.is_none()
                    && req.impact() != crate::permissions::Impact::ProtectedReplace
                    && matches!(store.needs_review(&req), Ok(false))
                    && req.verify().is_ok());
            // Each review action opens the whole group. Prefer an unanswered item as its label.
            if (req.batch.is_some() || req.destination().is_some())
                && !(approved && req.copy_number.is_some())
                && req.impact() != crate::permissions::Impact::ProtectedReplace
            {
                if let Some((lead, ready, missing)) = groups.iter_mut().find(|(item, _, _)| {
                    item.same_review(&req)
                        && item.copy_number.is_none()
                        && item.impact() != crate::permissions::Impact::ProtectedReplace
                }) {
                    if !approved {
                        if *ready {
                            *lead = req;
                            *ready = false;
                        }
                        *missing += 1;
                    }
                    continue;
                }
            }
            groups.push((req, approved, usize::from(!approved)));
        }
        let mut requests = Vec::new();
        for (req, approved, missing) in groups {
            requests.push(json!({"id":req.id,"task":req.task,"target":req.target,
                "missing":missing,
                "copy":req.proposed_copy().filter(|_|approved).map(|path|json!({"number":req.copy_number,"target":path})),
                "tool":req.tool(),"destination":req.destination(),
                "append":req.impact()==crate::permissions::Impact::Append,
                "replace":req.impact()==crate::permissions::Impact::ProtectedReplace,
                "revision":req.revision,"approved":approved && req.impact()!=crate::permissions::Impact::ProtectedReplace}));
        }
        if expired {
            book.save()?;
            self.task_finished.send_replace(());
        }
        Ok(json!({"requests":requests}))
    }

    pub(super) async fn resume_file(
        self: &Arc<Self>,
        id: &str,
        revision: i64,
        copy: Option<CopyDecision>,
    ) -> Result<Value> {
        self.ensure_available()?;
        let handler = self.handler();
        let store = handler.permissions().context("Missing permission store")?;
        let (req, approved) = store
            .waiting()?
            .into_iter()
            .find(|(r, _)| r.id == id && r.revision == revision)
            .context("Approval expired")?;
        let _review = self.begin_spawn(&format!("review/{}", req.task))?;
        let scene = {
            let book = self.ledger.lock().await;
            let row = book
                .task(&req.task)
                .filter(|r| {
                    r.status() == LedgerTaskStatus::WaitingApproval
                        && r.permission_subject.as_deref() == Some(store.subject())
                        && !r.unverified_creation()
                })
                .context("Task unavailable")?;
            anyhow::ensure!(
                Path::new(&row.workdir).canonicalize()? == req.workspace,
                "Task workspace changed"
            );
            row.scene_id.clone()
        };
        if let Some(choice) = copy {
            anyhow::ensure!(approved, "Permission changed");
            let resolved = store.decide_copy(&req, choice.number, choice.save)?;
            if resolved.as_ref().is_some_and(|r| r.copy_number.is_some()) {
                return Ok(json!({"delivery":"conflict"}));
            }
            let item = resolved.unwrap_or(req);
            let target = item.target.clone();
            self.resume_step(store, item, choice.save, None, false)
                .await?;
            return Ok(if choice.save {
                json!({"delivery":"saved","target":target})
            } else {
                json!({"delivery":"cancelled"})
            });
        }
        anyhow::ensure!(
            !approved || req.copy_number.is_none(),
            "Choose a copy or cancel"
        );
        let task = req.task.clone();
        let replacement = req.impact() == crate::permissions::Impact::ProtectedReplace;
        anyhow::ensure!(
            !replacement || self.running.available_permits() > 0,
            "Wait for an available executor before confirming replacement"
        );
        // A previous attempt may have stopped before claim (e.g. a file lock).
        // Never let a previous replacement confirmation authorize a later attempt.
        if approved && replacement {
            store.expire_confirmation(&req)?;
        }
        let approved = approved && !replacement;
        let mut group = if !replacement && (req.batch.is_some() || req.destination().is_some()) {
            store
                .waiting()?
                .into_iter()
                .filter(|(item, ready)| {
                    !(*ready && item.copy_number.is_some())
                        && item.same_review(&req)
                        && item.impact() != crate::permissions::Impact::ProtectedReplace
                })
                .collect::<Vec<_>>()
        } else {
            vec![(req, approved)]
        };
        anyhow::ensure!(
            group.iter().any(|(item, _)| item.id == id),
            "Approval expired"
        );
        for (item, ready) in &mut group {
            if !*ready { store.refresh_pending_copy(item)?; }
        }
        let missing: Vec<_> = group
            .iter()
            .filter(|(_, ok)| !*ok)
            .map(|(item, _)| item)
            .collect();
        tracing::info!(task_id=%task, request_id=%id, revision, pending=missing.len(), count=group.len(), "Resuming file approval");
        let answers = review_files(handler.as_ref(), store, &missing, scene.as_deref()).await?;
        let decisions: Vec<_> = missing.into_iter().zip(answers).collect();
        let denied: HashSet<_> = decisions
            .iter()
            .filter(|(_, answer)| *answer == Answer::Deny)
            .map(|(item, _)| item.id.clone())
            .collect();
        // Confirmation and replacement must be adjacent. A saturated executor
        // leaves the confirmation unanswered. Other grants may wait for capacity.
        let mut immediate = if replacement && !denied.contains(id) {
            Some(
                self.running
                    .clone()
                    .try_acquire_owned()
                    .context("Executor busy. Confirm again when available")?,
            )
        } else {
            None
        };
        if !decisions.is_empty() {
            let book = self.ledger.lock().await;
            anyhow::ensure!(
                book.task(&task)
                    .is_some_and(|row| row.status() == LedgerTaskStatus::WaitingApproval
                        && row.permission_subject.as_deref() == Some(store.subject())),
                "Task stopped"
            );
            let revision = store.answer_many(&decisions)?;
            for (req, _) in &mut group { req.revision = revision; }
        }
        let count = group.len();
        let mut result = Value::Null;
        for (index, (item, _)) in group.into_iter().enumerate() {
            let allowed = !denied.contains(&item.id);
            if allowed && store.defer_collision(&item)? {
                result = json!({"waiting":true});
                continue;
            }
            result = self
                .resume_step(store, item, allowed, immediate.take(), index + 1 < count)
                .await?;
        }
        Ok(result)
    }

    async fn resume_step(
        self: &Arc<Self>,
        store: &Store,
        req: Request,
        allowed: bool,
        immediate: Option<OwnedSemaphorePermit>,
        more: bool,
    ) -> Result<Value> {
        let task = req.task.clone();
        let call_id = req.call_id.clone();
        let tool = req.tool().to_owned();
        let mut step = FileStep::new(&req);
        let req_cancelled_copy = !allowed && req.copy_number.is_some();
        let result = if allowed {
            let _slot = match immediate {
                Some(permit) => permit,
                None => self.running.clone().acquire_owned().await?,
            };
            let delivery = Delivery {
                owner: self.clone(),
                copy_queue: Arc::default(),
                access: None,
                id: task.clone(),
                live: None,
                request: None,
                call_id: None,
                route: String::new(),
                grant_route: None,
            };
            delivery.execute(store, req).await
        } else {
            step.outcome = if req_cancelled_copy {
                Outcome::Cancelled
            } else {
                Outcome::Denied
            };
            let message = if req_cancelled_copy {
                "User cancelled delivery. No file created or replaced. Do not retry delivery."
            } else {
                "User denied this operation. Do not ask again or retry."
            };
            Ok(json!({"denied":true,"isError":true,"content":[{"type":"text","text":message}]}))
        };
        let mut book = self.ledger.lock().await;
        if book
            .task(&task)
            .is_some_and(|r| r.status() == LedgerTaskStatus::WaitingApproval)
        {
            if let (Some(call_id), Ok(value)) = (call_id, &result) {
                if let Some(checkpoint) = book
                    .tasks
                    .iter_mut()
                    .find(|r| r.task_id == task)
                    .and_then(|r| r.checkpoint.as_mut())
                {
                    if allowed && value["isError"] == true {
                        step.outcome = Outcome::Unverified;
                    }
                    checkpoint.record_file(&call_id, &tool, Some(step), value);
                    book.save()?;
                    if more || store.has_waiting(&task)? {
                        return Ok(json!({"waiting":true}));
                    }
                    drop(book);
                    self.schedule_checkpoint(task);
                    return Ok(json!({"resuming":true}));
                }
            }
            if more || store.has_waiting(&task)? {
                return result;
            }
            // The file receipt alone cannot attest completion of a whole model run.
            let message = if book
                .task(&task)
                .is_some_and(TaskRecord::unverified_creation)
            {
                ledger::VERIFY_CREATION
            } else {
                "The file decision was resolved. Continue the original task to finish remaining work."
            };
            book.finish_task(&task, LedgerTaskStatus::Interrupted, 0, 0, Some(message));
            book.save()?;
            self.task_finished.send_replace(());
        }
        result
    }
}
