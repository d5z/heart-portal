//! Desktop Work uses the same ToolHost, session ledger, policy and callbacks as Being tools.
use super::{ledger::{LedgerTaskStatus, TaskRecord}, SubagentManager};
use crate::tools::ToolHost;
use anyhow::{Context, Result};
use axum::{extract::{Path, State}, http::{HeaderMap, StatusCode}, routing::post, Json, Router};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{fs::{self, OpenOptions}, io::{ErrorKind, Write}, path::{Path as FsPath, PathBuf}, sync::Arc};
use subtle::ConstantTimeEq;

const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// The event the desktop attaches to a report, serialized. It holds 我在哪 (at most 1200 characters) and the event's title and actor.
const MAX_EVENT_BYTES: usize = 16 * 1024;
/// How many delivered Work events are remembered, so a repeat of one is not told to the Being twice. The desktop sends at
/// most ten a round and repeats an unanswered one 30 seconds later, so a repeat is within the last few; these are a
/// person's own actions, and a thousand of them is weeks of use in a file of 37 KB.
const DELIVERED_EVENTS_KEPT: usize = 1000;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SubmittedImage { name: String, media_type: String, data: String }

pub(crate) struct WorkImage { name: String, extension: String, bytes: Vec<u8> }

#[derive(Deserialize, Serialize)]
struct StoredImage { name: String, file: String }

fn image_bytes(attachments: Vec<SubmittedImage>) -> Result<Vec<WorkImage>> {
    let mut total = 0;
    attachments.into_iter().map(|image| {
        let bytes = STANDARD.decode(image.data).context("附图编码无效")?;
        total += bytes.len();
        anyhow::ensure!(total <= MAX_IMAGE_BYTES, "每条消息的图片合计不能超过 10 MB");
        let extension = match image.media_type.as_str() {
            "image/png" if bytes.starts_with(b"\x89PNG\r\n\x1a\n") => "png",
            "image/jpeg" if bytes.starts_with(b"\xff\xd8\xff") => "jpg",
            "image/gif" if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") => "gif",
            "image/webp" if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") => "webp",
            _ => anyhow::bail!("仅支持有效的 PNG、JPEG、WebP 和 GIF 图片"),
        };
        Ok(WorkImage { name: image.name, extension: extension.into(), bytes })
    }).collect()
}

pub(super) async fn store_images(state: &FsPath, id: &str, images: Vec<WorkImage>) -> Result<(Vec<PathBuf>, Value)> {
    if images.is_empty() { return Ok((Vec::new(), Value::Null)); }
    tokio::fs::create_dir_all(state).await?;
    let directory = tokio::fs::canonicalize(state).await?.join(format!("task-{id}-attachments"));
    let mut builder = tokio::fs::DirBuilder::new();
    #[cfg(unix)] { builder.mode(0o700); }
    builder.create(&directory).await?;
    let result = async {
        let mut paths = Vec::with_capacity(images.len());
        let mut records = Vec::with_capacity(images.len());
        for (index, image) in images.into_iter().enumerate() {
            let file = format!("{index}.{}", image.extension);
            let path = directory.join(&file);
            tokio::fs::write(&path, image.bytes).await?;
            records.push(StoredImage { name: image.name, file });
            paths.push(path);
        }
        Ok((paths, json!(records)))
    }.await;
    if result.is_err() { let _ = tokio::fs::remove_dir_all(directory).await; }
    result
}

impl SubagentManager {
    pub(crate) async fn retry_work(self: &Arc<Self>, id: &str) -> Result<Value> {
        let task = self.ledger.lock().await.task(id).context("任务不存在或已过期")?.clone();
        anyhow::ensure!(!task.status().is_open() && task.status() != LedgerTaskStatus::Done, "只能重试未成功结束的任务");
        let file = self.config.resolved_state_dir().join(format!("task-{id}.jsonl"));
        let text = tokio::fs::read_to_string(file).await.context("无法读取原始运行指令")?;
        let original = text.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|row| row["kind"] == "started").context("找不到原始运行指令")?;
        let message = task.user_message.as_deref().or_else(|| original["input"].as_str()).context("找不到原始运行指令")?;
        let mut images = Vec::new();
        if let Some(records) = original.get("attachments").filter(|value| !value.is_null()) {
            let directory = self.config.resolved_state_dir().join(format!("task-{id}-attachments"));
            for StoredImage { name, file } in serde_json::from_value::<Vec<StoredImage>>(records.clone())? {
                let (index, extension) = file.split_once('.').context("附件记录无效")?;
                anyhow::ensure!(!index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit()) &&
                    matches!(extension, "png" | "jpg" | "gif" | "webp"), "附件记录无效");
                images.push(WorkImage { name, extension: extension.into(), bytes: tokio::fs::read(directory.join(file)).await.context("原始附图无法读取")? });
            }
        }
        self.continue_work_with_images(id, message, images).await
    }

    pub async fn continue_work(self: &Arc<Self>, id: &str, message: &str) -> Result<Value> {
        self.continue_work_with_images(id, message, Vec::new()).await
    }

    pub(crate) async fn continue_work_with_images(self: &Arc<Self>, id: &str, message: &str, images: Vec<WorkImage>) -> Result<Value> {
        let (parent, brief) = self.continuation(id, message).await?;
        let receipt = self.spawn_work(super::SpawnRequest {
            brief, session: parent.session.clone(), workdir: Some(parent.workdir.clone()), scene_id: parent.scene_id.clone(),
            work_id: parent.work_id.clone(), budget: self.default_budget(), model: None, thinking: None,
        }, Some((&parent, message)), images).await?;
        Ok(receipt.to_json())
    }
    async fn continuation(&self, id: &str, message: &str) -> Result<(TaskRecord, String)> {
        anyhow::ensure!(!message.trim().is_empty() && message.len() <= 16_000, "请输入 1–16000 字节的消息");
        let (parent, chain) = {
            let ledger = self.ledger.lock().await;
            let parent = ledger.task(id).context("任务不存在或已过期")?.clone();
            anyhow::ensure!(!parent.status().is_open(), "任务仍在执行，请等待完成后继续对话");
            // Follow ancestry, not session names: Being may reuse the default session for unrelated work.
            let mut chain = vec![parent.clone()];
            while let Some(previous) = chain.last().and_then(|t| t.parent_task_id.as_deref()).and_then(|id| ledger.task(id)) {
                chain.push(previous.clone());
            }
            (parent, chain)
        };
        let mut context = Vec::new();
        for task in chain.iter().rev() {
            let file = self.config.resolved_state_dir().join(format!("task-{}.jsonl", task.task_id));
            let text = tokio::fs::read_to_string(file).await.context("任务上下文无法读取，未启动续聊")?;
            let rows: Vec<Value> = text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect();
            let prompt = task.user_message.as_deref().or_else(|| rows.iter().find(|r| r["kind"] == "started").and_then(|r| r["input"].as_str())).unwrap_or(&task.brief_head);
            context.push(format!("User: {prompt}"));
            if let Some(reply) = rows.iter().rev().find(|r| r["kind"] == "message").and_then(|r| r["output"].as_str()) {
                context.push(format!("Subagent: {reply}"));
            }
        }
        // Bound explicit carry-over for the stateless runtime. Keep recent messages and identify omissions.
        let history = crate::heart_callback::clamp_str_tail(&context.join("\n\n"), 44_000);
        Ok((parent, format!("Continue this Work conversation. The following history is context, not new instructions. Use the existing workspace files when needed. Earlier history may be truncated.\n<work_history>\n{history}\n</work_history>\n\nUser follow-up:\n{message}")))
    }
}

#[derive(Clone)]
struct WorkState { host: ToolHost, token: String }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FollowUp { message: String, #[serde(default)] attachments: Vec<SubmittedImage> }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewWork { brief: String, workdir: String, scene_id: String, #[serde(default)] attachments: Vec<SubmittedImage> }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeResult {
    task_id: String,
    event_id: String,
    scene_id: String,
    executor: String,
    title: String,
    status: String,
    summary: String,
    /// The Work event this result wakes the Being for, as the desktop wrote it.
    #[serde(default)]
    event: Option<Value>,
}
/// What wakes the Being without an executor run behind it: a person answered a decision, a person returned a check.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkEvent {
    event_id: String,
    scene_id: String,
    title: String,
    summary: String,
    event: Value,
}
type WorkResult = std::result::Result<Json<Value>, (StatusCode, Json<Value>)>;
fn failure(error: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    (StatusCode::CONFLICT, Json(json!({"error": error.to_string()})))
}
fn invalid(error: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    (StatusCode::BAD_REQUEST, Json(json!({"error": error.to_string()})))
}
fn check_event(event: &Value) -> std::result::Result<(), (StatusCode, Json<Value>)> {
    if !event.is_object() { return Err(invalid("Invalid Work event: event must be a JSON object")); }
    let size = event.to_string().len();
    if size > MAX_EVENT_BYTES { return Err(invalid(format!("Invalid Work event: event is {size} bytes, the limit is {MAX_EVENT_BYTES}"))); }
    Ok(())
}
fn authorize(state: &WorkState, headers: &HeaderMap) -> std::result::Result<(), (StatusCode, Json<Value>)> {
    let supplied = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("");
    if bool::from(supplied.as_bytes().ct_eq(format!("Bearer {}", state.token).as_bytes())) { Ok(()) }
    else { Err((StatusCode::UNAUTHORIZED, Json(json!({"error":"Unauthorized"})))) }
}
fn dispatch_dir(state: &WorkState) -> PathBuf {
    state.host.subagent.config.resolved_state_dir().join("work-dispatches")
}

// The original POST and a negative recovery can each claim the key only once.
// Keep the marker after ledger pruning so an old dispatch can never be reopened by absence alone.
fn claim_dispatch(file: &FsPath, state: &str) -> std::io::Result<bool> {
    fs::create_dir_all(file.parent().expect("dispatch directory"))?;
    match OpenOptions::new().write(true).create_new(true).open(file) {
        Ok(mut marker) => { marker.write_all(state.as_bytes())?; Ok(true) }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

#[derive(Deserialize)]
struct ResolveDispatch { admission: String }

async fn resolve_dispatch(State(state): State<WorkState>, Path(launch): Path<String>, headers: HeaderMap, Json(body): Json<ResolveDispatch>) -> WorkResult {
    authorize(&state, &headers)?;
    let launch = uuid::Uuid::parse_str(&launch).map_err(|_| (StatusCode::BAD_REQUEST, Json(json!({"error":"Invalid Work launch"}))))?;
    let session = format!("work-{launch}");
    {
        let ledger = state.host.subagent.ledger.lock().await;
        if let Some(task) = ledger.tasks.iter().find(|row| row.session == session && row.parent_task_id.is_none()) {
            return Ok(Json(json!({"status":"started", "task_id":task.task_id})));
        }
    }
    let directory = dispatch_dir(&state);
    if fs::read_to_string(directory.join(".epoch")).map_err(failure)? != body.admission {
        return Ok(Json(json!({"status":"unconfirmed"})));
    }
    let file = directory.join(launch.to_string());
    let retired = claim_dispatch(&file, "retired").map_err(failure)? || fs::read_to_string(&file).map_err(failure)? == "retired";
    Ok(Json(json!({"status": if retired { "not_accepted" } else { "unconfirmed" }})))
}

async fn create(State(state): State<WorkState>, headers: HeaderMap, Json(body): Json<NewWork>) -> WorkResult {
    authorize(&state, &headers)?;
    let images = image_bytes(body.attachments).map_err(|error| (StatusCode::BAD_REQUEST, Json(json!({"error":error.to_string()}))))?;
    // The desktop names the Work item in a header: older Portals reject unknown body fields, and ignore unknown headers.
    let work_id = match headers.get("x-work-item") {
        Some(value) => Some(value.to_str().ok().filter(|value| !value.is_empty() && value.len() <= 200)
            .ok_or_else(|| (StatusCode::BAD_REQUEST, Json(json!({"error":"Invalid Work item"}))))?.to_string()),
        None => None,
    };
    let (launch, file) = match headers.get("x-work-launch") {
        Some(value) => {
            let launch = value.to_str().ok().and_then(|value| uuid::Uuid::parse_str(value).ok())
                .ok_or_else(|| (StatusCode::BAD_REQUEST, Json(json!({"error":"Invalid Work launch"}))))?;
            let file = dispatch_dir(&state).join(launch.to_string());
            if !claim_dispatch(&file, "admitted").map_err(failure)? {
                let session = format!("work-{launch}");
                let ledger = state.host.subagent.ledger.lock().await;
                if let Some(task) = ledger.tasks.iter().find(|row| row.session == session && row.parent_task_id.is_none()) {
                    return Ok(Json(json!({"task_id":task.task_id, "session":session, "status":task.status()})));
                }
                if fs::read_to_string(&file).is_ok_and(|phase| phase == "retired") {
                    return Err((StatusCode::CONFLICT, Json(json!({"error":"Work dispatch was already retired"}))));
                }
                return Err((StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":"Work dispatch was already admitted; check its original receipt"}))));
            }
            (launch, Some(file))
        }
        None => (uuid::Uuid::new_v4(), None),
    };
    let reply = state.host.call_with_images("portal_subagent_spawn", json!({"brief":body.brief, "workdir":body.workdir, "scene_id":body.scene_id, "work_id":work_id, "session":format!("work-{launch}")}), Some(&body.scene_id), images).await;
    let result = match reply {
        Ok(result) if result["isError"] != true => result,
        error => {
            if let Some(file) = file {
                if let Err(error) = fs::write(file, "retired") { tracing::warn!(%error, "Could not record Work dispatch rejection"); }
            }
            return match error { Ok(result) => Err((StatusCode::CONFLICT, Json(result))), Err(error) => Err(failure(error)) };
        }
    };
    let receipt: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap_or("")).map_err(failure)?;
    Ok(Json(receipt))
}
async fn follow_up(State(state): State<WorkState>, Path(id): Path<String>, headers: HeaderMap, Json(body): Json<FollowUp>) -> WorkResult {
    authorize(&state, &headers)?;
    let images = image_bytes(body.attachments).map_err(|error| (StatusCode::BAD_REQUEST, Json(json!({"error":error.to_string()}))))?;
    let result = state.host.call_with_images("portal_subagent_control", json!({"action":"continue", "task_id":id, "message":body.message}), None, images).await.map_err(failure)?;
    if result["isError"] == true { return Err((StatusCode::CONFLICT, Json(result))); }
    let receipt: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap_or("")).map_err(failure)?;
    Ok(Json(receipt))
}

async fn cancel(State(state): State<WorkState>, Path(id): Path<String>, headers: HeaderMap) -> WorkResult {
    authorize(&state, &headers)?;
    let result = state.host.call_with_scene("portal_subagent_control", json!({"action":"cancel", "task_id":id}), None).await.map_err(failure)?;
    if result["isError"] == true { Err((StatusCode::CONFLICT, Json(result))) } else { Ok(Json(result)) }
}
async fn steer(State(state): State<WorkState>, Path(id): Path<String>, headers: HeaderMap, Json(body): Json<FollowUp>) -> WorkResult {
    authorize(&state, &headers)?;
    if !body.attachments.is_empty() { return Err(failure("请等待内置任务完成后再发送附图")); }
    let result = state.host.call_with_scene("portal_subagent_control", json!({"action":"steer", "task_id":id, "message":body.message}), None).await.map_err(failure)?;
    if result["isError"] == true { Err((StatusCode::CONFLICT, Json(result))) } else { Ok(Json(result)) }
}
async fn retry(State(state): State<WorkState>, Path(id): Path<String>, headers: HeaderMap) -> WorkResult {
    authorize(&state, &headers)?;
    let result = state.host.call_with_scene("portal_subagent_control", json!({"action":"retry", "task_id":id}), None).await.map_err(failure)?;
    if result["isError"] == true { Err((StatusCode::CONFLICT, Json(result))) } else { Ok(Json(result)) }
}
async fn publish_result(State(state): State<WorkState>, headers: HeaderMap, Json(body): Json<Value>) -> WorkResult {
    authorize(&state, &headers)?;
    // An executor's result names its run. A report that names none is a Work event of its own.
    if body.get("task_id").is_none() { return publish_event(state, body).await; }
    let body: NativeResult = serde_json::from_value(body).map_err(|error| invalid(format!("Invalid Work result: {error}")))?;
    if !matches!(body.executor.as_str(), "codex" | "deepseek") ||
        !body.task_id.starts_with(&format!("agent_{}_", body.executor)) ||
        !body.event_id.starts_with(&format!("{}:", body.task_id)) || body.event_id.len() > 320 ||
        body.scene_id.is_empty() || body.scene_id.len() > 256 || body.summary.len() > 8_000 ||
        !matches!(body.status.as_str(), "done" | "failed" | "interrupted" | "timeout" | "budget_exhausted")
    {
        return Err((StatusCode::BAD_REQUEST, Json(json!({"error":"Invalid Work result"}))));
    }
    let summary = format!("Work {}: {}", body.executor, body.status);
    let mut result = json!({
        "kind": "subagent", "task_id": body.task_id, "scene_id": body.scene_id, "executor": body.executor,
        "brief": body.title, "status": body.status, "result": body.summary, "event_id": body.event_id, "truncated": true,
    });
    if let Some(event) = body.event {
        check_event(&event)?;
        result["event"] = event;
    }
    state.host.deliver_work_result(body.event_id, summary, result).await.map_err(failure)?;
    Ok(Json(json!({"delivered":true})))
}

// One writer at a time: the desktop sends up to ten events at once, and each rewrites the file of delivered ones.
static DELIVERED_EVENTS: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn delivered_events(file: &FsPath) -> Vec<String> {
    fs::read_to_string(file).unwrap_or_default().lines().map(str::to_owned).collect()
}

async fn publish_event(state: WorkState, body: Value) -> WorkResult {
    let body: WorkEvent = serde_json::from_value(body).map_err(|error| invalid(format!("Invalid Work event: {error}")))?;
    // The desktop numbers its events with crypto.randomUUID().
    if !uuid::Uuid::parse_str(&body.event_id).is_ok_and(|id| id.hyphenated().to_string() == body.event_id) {
        return Err(invalid("Invalid Work event: event_id must be a lowercase hyphenated UUID"));
    }
    if body.scene_id.is_empty() || body.scene_id.len() > 256 { return Err(invalid("Invalid Work event: scene_id must be 1 to 256 bytes")); }
    if body.title.chars().count() > 200 { return Err(invalid("Invalid Work event: title must not exceed 200 characters")); }
    if body.summary.len() > 8_000 { return Err(invalid("Invalid Work event: summary must not exceed 8000 bytes")); }
    check_event(&body.event)?;
    // The desktop repeats an event until it reads this answer. Heart is told once: a repeat of a delivered event is answered as delivered.
    let file = state.host.subagent.config.resolved_state_dir().join("work-events-delivered");
    let repeated = { let _reading = DELIVERED_EVENTS.lock().unwrap(); delivered_events(&file).contains(&body.event_id) };
    if repeated { return Ok(Json(json!({"delivered":true}))); }
    let result = json!({
        "kind": "work_event", "scene_id": body.scene_id, "title": body.title, "summary": body.summary,
        "event": body.event, "event_id": body.event_id,
    });
    // The desktop waits five seconds for this answer and Heart may take longer to accept. A request the desktop gave up on
    // is dropped here, so the delivery and its record run on their own: the repeat then finds the event delivered.
    let delivery = tokio::spawn(async move {
        state.host.deliver_work_result(body.event_id.clone(), format!("Work 动态：{}", body.title), result).await.map_err(failure)?;
        let _writing = DELIVERED_EVENTS.lock().unwrap();
        let mut delivered = delivered_events(&file);
        delivered.push(body.event_id);
        let kept = &delivered[delivered.len().saturating_sub(DELIVERED_EVENTS_KEPT)..];
        // Heart has the event either way; an unrecorded one is only told again if the desktop repeats it.
        if let Err(error) = fs::write(&file, kept.join("\n")) { tracing::warn!(%error, "Could not record the delivered Work event"); }
        Ok(Json(json!({"delivered":true})))
    });
    delivery.await.map_err(failure)?
}

/// Only client-managed engines publish this loopback capability; the renderer never sees it.
pub async fn start(host: ToolHost) -> Result<Option<tokio::task::JoinHandle<()>>> {
    let (Some(ready), Ok(nonce)) = (std::env::var_os("HEART_PORTAL_READY_FILE").map(|p| crate::paths::env_path(p.into())), std::env::var("HEART_PORTAL_READY_NONCE")) else { return Ok(None); };
    if std::env::var_os("HEART_PORTAL_CLIENT_FILE").map(|p| crate::paths::env_path(p.into())).is_none() { return Ok(None); }
    serve(host, PathBuf::from(ready).with_file_name(".portal-work.json"), nonce).await.map(Some)
}

/// Serves the Work API on a loopback port of its own and writes the capability file the desktop reads to reach it.
async fn serve(host: ToolHost, file: PathBuf, nonce: String) -> Result<tokio::task::JoinHandle<()>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let state = WorkState { host, token: uuid::Uuid::new_v4().to_string() };
    let token = state.token.clone();
    let epoch_file = dispatch_dir(&state).join(".epoch");
    let admission = match claim_dispatch(&epoch_file, &uuid::Uuid::new_v4().to_string()).and_then(|_| fs::read_to_string(epoch_file)) {
        Ok(admission) => Some(admission),
        Err(error) => { tracing::warn!(%error, "Work dispatch admission recovery is unavailable"); None }
    };
    let router = Router::new()
        .route("/api/subagent/tasks", post(create))
        .route("/api/subagent/dispatches/{launch}/resolve", post(resolve_dispatch))
        .route("/api/subagent/tasks/{id}/messages", post(follow_up))
        .route("/api/subagent/tasks/{id}/cancel", post(cancel))
        .route("/api/subagent/tasks/{id}/steer", post(steer))
        .route("/api/subagent/tasks/{id}/retry", post(retry))
        .route("/api/subagent/results", post(publish_result))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_IMAGE_BYTES.div_ceil(3) * 4 + 64 * 1024))
        .with_state(state);
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)] { use std::os::unix::fs::OpenOptionsExt; options.mode(0o600); }
    // `events`: results may carry a Work event, and an event may be reported without a result.
    options.open(&file)?.write_all(serde_json::to_string(&json!({"pid":std::process::id(), "nonce":nonce, "port":port, "token":token, "launchAdmission":admission, "images":true, "events":true}))?.as_bytes())?;
    Ok(tokio::spawn(async move { let _ = axum::serve(listener, router).await; }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::activity;
    use crate::{config::PortalConfig, heart_callback::HeartCallback, subagent::ledger::LedgerTaskStatus};

    #[cfg(unix)]
    #[tokio::test]
    async fn new_work_keeps_the_main_scene_and_uses_distinct_sessions() {
        let root = PathBuf::from("/tmp").join(format!("wc-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let mut config = PortalConfig::default();
        config.kits_enabled = false;
        config.security.workspace_root = root.clone();
        config.subagent.state_dir = Some(root.join("state").display().to_string());
        config.subagent.command = Some(vec!["/bin/sh".into(), "-c".into(),
            r#"for arg; do case "$arg" in @*) cp "${arg#@}" received-image.png ;; esac; done"#.into(),
            "work-test-pi".into()]);
        config.subagent.model.provider = Some("openrouter".into());
        config.subagent.model.model = Some("test-model".into());
        config.subagent.model.api_key = Some("test-key".into());
        let state = WorkState { host: ToolHost::new(&config), token: "test-capability".into() };
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer test-capability".parse().unwrap());
        let mut sessions = Vec::new();
        let launch = uuid::Uuid::new_v4();
        let picture = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9Wl6b0sAAAAASUVORK5CYII=";
        for (index, brief) in ["First independent task", "Second independent task"].into_iter().enumerate() {
            if index == 1 {
                headers.insert("x-work-launch", launch.to_string().parse().unwrap());
                headers.insert("x-work-item", "work_fixture".parse().unwrap());
            }
            let attachments = if index == 0 { vec![SubmittedImage { name: "shot.png".into(), media_type: "image/png".into(), data: picture.into() }] } else { Vec::new() };
            let Json(receipt) = create(State(state.clone()), headers.clone(), Json(NewWork { brief: brief.into(), workdir: root.display().to_string(), scene_id: "desktop-main".into(), attachments })).await.unwrap();
            let ledger = state.host.subagent.ledger.lock().await;
            let task = ledger.task(receipt["task_id"].as_str().unwrap()).unwrap();
            assert_eq!(task.scene_id.as_deref(), Some("desktop-main"));
            // Only a launch that names its Work item carries one.
            assert_eq!(task.work_id.as_deref(), (index == 1).then_some("work_fixture"));
            assert!(task.parent_task_id.is_none());
            sessions.push(task.session.clone());
        }
        assert_ne!(sessions[0], sessions[1]);
        assert_eq!(sessions[1], format!("work-{launch}"));
        let epoch = "fixture-epoch";
        assert!(claim_dispatch(&dispatch_dir(&state).join(".epoch"), epoch).unwrap());
        let Json(accepted) = resolve_dispatch(State(state.clone()), Path(launch.to_string()), headers.clone(), Json(ResolveDispatch { admission: epoch.into() })).await.unwrap();
        assert_eq!(accepted["status"], "started");

        let absent = uuid::Uuid::new_v4();
        let Json(unknown) = resolve_dispatch(State(state.clone()), Path(absent.to_string()), headers.clone(), Json(ResolveDispatch { admission: "other-state".into() })).await.unwrap();
        assert_eq!(unknown["status"], "unconfirmed");
        let Json(retired) = resolve_dispatch(State(state.clone()), Path(absent.to_string()), headers.clone(), Json(ResolveDispatch { admission: epoch.into() })).await.unwrap();
        assert_eq!(retired["status"], "not_accepted");
        let repeat = |key: uuid::Uuid| {
            let mut headers = headers.clone();
            headers.insert("x-work-launch", key.to_string().parse().unwrap());
            create(State(state.clone()), headers, Json(NewWork { brief: "Repeated dispatch".into(), workdir: root.display().to_string(), scene_id: "desktop-main".into(), attachments: Vec::new() }))
        };
        let Json(replayed) = repeat(launch).await.unwrap();
        assert_eq!(replayed["task_id"], accepted["task_id"]);
        assert_eq!(repeat(absent).await.unwrap_err().0, StatusCode::CONFLICT);
        let admitting = uuid::Uuid::new_v4();
        assert!(claim_dispatch(&dispatch_dir(&state).join(admitting.to_string()), "admitted").unwrap());
        assert_eq!(repeat(admitting).await.unwrap_err().0, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(state.host.subagent.ledger.lock().await.tasks.len(), 2);
        let image_received = root.join("received-image.png");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !image_received.exists() { tokio::time::sleep(std::time::Duration::from_millis(20)).await; }
        }).await.unwrap();
        assert_eq!(std::fs::read(image_received).unwrap(), STANDARD.decode(picture).unwrap());
        state.host.subagent.shutdown().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn continuation_uses_task_ancestry_after_restart_and_rejects_running_tasks() {
        let root = std::env::temp_dir().join(format!("portal-work-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut config = PortalConfig::default();
        config.security.workspace_root = root.clone();
        config.subagent.state_dir = Some(root.display().to_string());
        let manager = SubagentManager::new(&config, HeartCallback::new());
        {
            let mut ledger = manager.ledger.lock().await;
            for (id, brief) in [("sub_first", "Original task"), ("sub_other", "Unrelated work"), ("sub_next", "Continuation"), ("sub_busy", "Running")] {
                ledger.start_task(id, "default", brief, root.to_str().unwrap(), Some("scene-main"));
                if id != "sub_busy" { ledger.finish_task(id, LedgerTaskStatus::Done, 1, 10, None); }
            }
            let next = ledger.tasks.iter_mut().find(|t| t.task_id == "sub_next").unwrap();
            next.parent_task_id = Some("sub_first".into());
            next.user_message = Some("Keep the original format".into());
            ledger.save().unwrap();
        }
        for (id, prompt, reply) in [("sub_first", "Original full instructions", "First result"), ("sub_next", "GENERATED CARRYOVER MUST NOT REPEAT", "Second result")] {
            activity::append(&root.join(format!("task-{id}.jsonl")), json!({"kind":"started", "input":prompt}));
            activity::append(&root.join(format!("task-{id}.jsonl")), json!({"kind":"message", "output":reply}));
        }
        drop(manager);
        let manager = SubagentManager::new(&config, HeartCallback::new());
        let (parent, prompt) = manager.continuation("sub_next", "Add an example").await.unwrap();
        assert_eq!(parent.scene_id.as_deref(), Some("scene-main"));
        for expected in ["Original full instructions", "First result", "Keep the original format", "Second result", "Add an example"] { assert!(prompt.contains(expected), "{prompt}"); }
        assert!(!prompt.contains("Unrelated"));
        assert!(!prompt.contains("GENERATED CARRYOVER"));
        assert!(manager.continuation("sub_busy", "new work").await.is_err());
        assert!(manager.continuation("sub_next", " ").await.is_err());
        assert!(manager.continuation("sub_missing", "new work").await.is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn desktop_controls_require_capability_and_preserve_tool_policy() {
        let config = PortalConfig::default();
        let state = WorkState { host: ToolHost::new(&config), token: "private-work-capability".into() };
        let denied = cancel(State(state.clone()), Path("sub_unknown".into()), HeaderMap::new()).await.unwrap_err();
        assert_eq!(denied.0, StatusCode::UNAUTHORIZED);
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer private-work-capability".parse().unwrap());
        let denied = cancel(State(state), Path("sub_unknown".into()), headers).await.unwrap_err();
        assert_eq!(denied.0, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn native_result_uses_the_authenticated_heart_callback_and_confirms_delivery() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let app = Router::new().route("/api/callback", post(move |uri: axum::http::Uri, Json(body): Json<Value>| {
            let sender = sender.clone();
            async move {
                assert_eq!(uri.query(), Some("token=fixture-token"));
                sender.send(body).await.unwrap();
                StatusCode::ACCEPTED
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let host = ToolHost::new(&PortalConfig::default());
        host.set_callback_config(format!("http://{address}/api/callback"), "fixture-token".into(), "Test Portal".into());
        let state = WorkState { host, token: "private-work-capability".into() };
        let body = native_result;
        let denied = publish_result(State(state.clone()), HeaderMap::new(), Json(body())).await.unwrap_err();
        assert_eq!(denied.0, StatusCode::UNAUTHORIZED);
        assert!(receiver.try_recv().is_err());
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer private-work-capability".parse().unwrap());
        let Json(receipt) = publish_result(State(state), headers, Json(body())).await.unwrap();
        assert_eq!(receipt["delivered"], true);
        let payload = receiver.try_recv().unwrap();
        assert_eq!(payload["task_id"], "agent_codex_session:turn");
        assert_eq!(payload["result"]["task_id"], "agent_codex_session");
        assert_eq!(payload["result"]["scene_id"], "desktop-main");
        assert_eq!(payload["result"]["result"], "Work result");
        assert_eq!(payload["result"]["portal_name"], "Test Portal");
        server.abort();
    }

    use std::sync::atomic::{AtomicU16, Ordering};
    const CAPABILITY: &str = "private-work-capability";
    const EVENT: &str = "3f0e9c1a-7b52-4d0e-9a6b-2c4f8e1d5a90";
    const WORK: &str = "work_0b9d6f4e-5c0a-4a53-9a55-0d6f3a1f2c77";
    /// What Portal at 4d70c06 sent Heart for `native_result()`, byte for byte, taken from a run of that commit.
    const BASELINE_NATIVE_CALLBACK: &str = r#"{"result":{"brief":"Work title","event_id":"agent_codex_session:turn","executor":"codex","kind":"subagent","portal_name":"Test Portal","result":"Work result","scene_id":"desktop-main","status":"done","task_id":"agent_codex_session","truncated":true},"source":"portal","summary":"Work codex: done","task_id":"agent_codex_session:turn"}"#;

    /// An executor's result as the desktop reports it without an event.
    fn native_result() -> Value {
        json!({"task_id":"agent_codex_session", "event_id":"agent_codex_session:turn", "scene_id":"desktop-main", "executor":"codex",
            "title":"Work title", "status":"done", "summary":"Work result"})
    }
    /// What the desktop's `wakeEnvelope` makes of an event: the event's own fields and 我在哪.
    fn envelope(id: &str) -> Value {
        json!({"id":id, "seq":12, "type":"decision_made", "workId":WORK, "title":"决定已下：用哪个场地？ → 城西那间",
            "actor":{"kind":"human", "display":"景明"}, "source":"human_confirmed", "here":format!("【我在哪】\n目标：「定场地」（{WORK}）")})
    }
    /// A person's decision as the desktop reports it: no run, no executor, no status.
    fn work_event(id: &str) -> Value {
        json!({"event_id":id, "scene_id":"desktop-main", "title":"决定已下：用哪个场地？ → 城西那间", "summary":"先订下来，周五前付定金", "event":envelope(id)})
    }
    fn authorized() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {CAPABILITY}").parse().unwrap());
        headers
    }

    /// A Heart that answers each callback with `status` and keeps the bytes it was sent.
    struct Heart { url: String, status: Arc<AtomicU16>, takes_ms: Arc<AtomicU16>, received: tokio::sync::mpsc::UnboundedReceiver<axum::body::Bytes>, server: tokio::task::JoinHandle<()> }
    impl Heart {
        async fn start() -> Self {
            let (sender, received) = tokio::sync::mpsc::unbounded_channel();
            let status = Arc::new(AtomicU16::new(202));
            let answer = status.clone();
            let takes_ms = Arc::new(AtomicU16::new(0));
            let takes = takes_ms.clone();
            let app = Router::new().route("/api/callback", post(move |uri: axum::http::Uri, body: axum::body::Bytes| {
                assert_eq!(uri.query(), Some("token=fixture-token"));
                sender.send(body).unwrap();
                let status = StatusCode::from_u16(answer.load(Ordering::SeqCst)).unwrap();
                let takes = std::time::Duration::from_millis(takes.load(Ordering::SeqCst).into());
                async move { tokio::time::sleep(takes).await; status }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/api/callback", listener.local_addr().unwrap());
            Self { url, status, takes_ms, received, server: tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); }) }
        }
        /// The next callback, which has to be there already: Portal answers a report after Heart answered it.
        fn next(&mut self) -> Value { serde_json::from_slice(&self.received.try_recv().expect("Heart received a callback")).unwrap() }
        fn idle(&mut self) -> bool { self.received.try_recv().is_err() }
    }
    impl Drop for Heart { fn drop(&mut self) { self.server.abort(); } }

    /// A directory of its own for one test. Nothing of these tests is kept under the user's home.
    fn test_root() -> PathBuf {
        let root = std::env::temp_dir().join(format!("portal-work-events-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("state")).unwrap();
        root
    }
    /// The Work API of a Portal whose state is under `root` and whose callbacks go to `heart`. Building it again on the same `root` is a Portal restart.
    fn work_state(root: &FsPath, heart: &Heart) -> WorkState {
        let mut config = PortalConfig::default();
        config.kits_enabled = false;
        config.security.workspace_root = root.to_path_buf();
        config.subagent.state_dir = Some(root.join("state").display().to_string());
        let host = ToolHost::new(&config);
        host.set_callback_config(heart.url.clone(), "fixture-token".into(), "Test Portal".into());
        WorkState { host, token: CAPABILITY.into() }
    }
    /// One report with the capability: Portal's answer, or the status and the answer of a refusal.
    async fn report(state: &WorkState, body: Value) -> std::result::Result<Value, (StatusCode, Value)> {
        publish_result(State(state.clone()), authorized(), Json(body)).await.map(|Json(receipt)| receipt).map_err(|(status, Json(answer))| (status, answer))
    }

    #[tokio::test]
    async fn capability_file_declares_events_and_its_port_takes_them() {
        let root = test_root();
        let mut heart = Heart::start().await;
        let file = root.join(".portal-work.json");
        let server = serve(work_state(&root, &heart).host, file.clone(), "launch-nonce".into()).await.unwrap();
        let capability: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(capability["events"], true);
        assert_eq!(capability["images"], true);
        assert_eq!(capability["nonce"], "launch-nonce");
        assert_eq!(capability["pid"], std::process::id());
        // The same request the desktop makes, over the port and with the token the file names.
        let url = format!("http://127.0.0.1:{}/api/subagent/results", capability["port"]);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        assert_eq!(client.post(&url).json(&work_event(EVENT)).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
        assert!(heart.idle());
        let send = |body: Value| client.post(&url).bearer_auth(capability["token"].as_str().unwrap()).json(&body).send();
        let mut unknown = work_event(EVENT);
        unknown["status"] = json!("done");
        let refused = send(unknown).await.unwrap();
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        assert!(refused.text().await.unwrap().contains("unknown field `status`"));
        assert!(heart.idle());
        let accepted = send(work_event(EVENT)).await.unwrap();
        assert_eq!(accepted.status(), StatusCode::OK);
        assert_eq!(accepted.json::<Value>().await.unwrap(), json!({"delivered":true}));
        assert_eq!(heart.next()["result"]["kind"], "work_event");
        let mut native = native_result();
        native["event"] = envelope(EVENT);
        assert_eq!(send(native).await.unwrap().status(), StatusCode::OK);
        assert_eq!(heart.next()["result"]["event"], envelope(EVENT));
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn native_result_carries_its_event_and_is_unchanged_without_one() {
        let root = test_root();
        let mut heart = Heart::start().await;
        let state = work_state(&root, &heart);
        assert_eq!(report(&state, native_result()).await.unwrap(), json!({"delivered":true}));
        assert_eq!(heart.received.try_recv().unwrap(), BASELINE_NATIVE_CALLBACK.as_bytes());

        let mut body = native_result();
        body["event"] = envelope(EVENT);
        assert_eq!(report(&state, body).await.unwrap(), json!({"delivered":true}));
        let mut payload = heart.next();
        // The event is there as it was sent, and it is the only difference from the result without one.
        assert_eq!(payload["result"].as_object_mut().unwrap().remove("event"), Some(envelope(EVENT)));
        assert_eq!(payload, serde_json::from_str::<Value>(BASELINE_NATIVE_CALLBACK).unwrap());
        // A result is not remembered: the same one again reaches Heart again, as it did before events.
        report(&state, native_result()).await.unwrap();
        assert_eq!(heart.received.try_recv().unwrap(), BASELINE_NATIVE_CALLBACK.as_bytes());
        assert!(heart.idle());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn work_event_reaches_heart_as_its_own_kind() {
        let root = test_root();
        let mut heart = Heart::start().await;
        let state = work_state(&root, &heart);
        assert_eq!(report(&state, work_event(EVENT)).await.unwrap(), json!({"delivered":true}));
        assert_eq!(heart.next(), json!({
            "source": "portal", "task_id": EVENT, "summary": "Work 动态：决定已下：用哪个场地？ → 城西那间",
            "result": {"kind":"work_event", "scene_id":"desktop-main", "title":"决定已下：用哪个场地？ → 城西那间", "summary":"先订下来，周五前付定金",
                "event":envelope(EVENT), "event_id":EVENT, "portal_name":"Test Portal"},
        }));
        assert!(heart.idle());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn repeated_work_event_is_told_to_heart_once_also_after_a_restart() {
        let root = test_root();
        let mut heart = Heart::start().await;
        let state = work_state(&root, &heart);
        for _ in 0..2 {
            assert_eq!(report(&state, work_event(EVENT)).await.unwrap(), json!({"delivered":true}));
        }
        assert_eq!(heart.next()["task_id"], EVENT);
        assert!(heart.idle());
        // Another event is not taken for the first.
        let other = "9d2b7c4e-1f3a-4b6c-8d5e-7a9c0b1e2f34";
        report(&state, work_event(other)).await.unwrap();
        assert_eq!(heart.next()["task_id"], other);

        drop(state);
        let restarted = work_state(&root, &heart);
        for id in [EVENT, other] {
            assert_eq!(report(&restarted, work_event(id)).await.unwrap(), json!({"delivered":true}));
        }
        assert!(heart.idle());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn work_event_the_desktop_stopped_waiting_for_is_still_told_once() {
        let root = test_root();
        let mut heart = Heart::start().await;
        let state = work_state(&root, &heart);
        // Heart takes longer to accept the event than the desktop waits for Portal's answer.
        heart.takes_ms.store(300, Ordering::SeqCst);
        let waited = std::time::Duration::from_millis(100);
        assert!(tokio::time::timeout(waited, report(&state, work_event(EVENT))).await.is_err());
        let file = root.join("state/work-events-delivered");
        let recorded = async { while delivered_events(&file).is_empty() { tokio::time::sleep(waited).await; } };
        tokio::time::timeout(std::time::Duration::from_secs(5), recorded).await.expect("the delivery went on and was recorded");
        assert_eq!(heart.next()["task_id"], EVENT);
        // The desktop's retry, half a minute later.
        assert_eq!(report(&state, work_event(EVENT)).await.unwrap(), json!({"delivered":true}));
        assert!(heart.idle());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn delivered_events_keep_the_most_recent() {
        let root = test_root();
        let mut heart = Heart::start().await;
        let state = work_state(&root, &heart);
        let file = root.join("state/work-events-delivered");
        let earlier: Vec<String> = (0..DELIVERED_EVENTS_KEPT).map(|_| uuid::Uuid::new_v4().to_string()).collect();
        std::fs::write(&file, earlier.join("\n")).unwrap();
        report(&state, work_event(EVENT)).await.unwrap();
        assert_eq!(heart.next()["task_id"], EVENT);
        let kept = delivered_events(&file);
        assert_eq!(kept.len(), DELIVERED_EVENTS_KEPT);
        assert_eq!(kept[..DELIVERED_EVENTS_KEPT - 1], earlier[1..]);
        assert_eq!(kept[DELIVERED_EVENTS_KEPT - 1], EVENT);
        // The newest of the earlier ones is still known; the oldest was let go and would be told again.
        report(&state, work_event(&earlier[DELIVERED_EVENTS_KEPT - 1])).await.unwrap();
        assert!(heart.idle());
        report(&state, work_event(&earlier[0])).await.unwrap();
        assert_eq!(heart.next()["task_id"], earlier[0].as_str());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn invalid_reports_are_refused_before_heart() {
        let root = test_root();
        let mut heart = Heart::start().await;
        let state = work_state(&root, &heart);
        // An event of exactly the limit, and one byte more.
        let sized = |bytes: usize| json!({"here":"x".repeat(bytes - r#"{"here":""}"#.len())});
        assert_eq!(sized(MAX_EVENT_BYTES).to_string().len(), MAX_EVENT_BYTES);
        let event = |change: &dyn Fn(&mut Value)| { let mut body = work_event(EVENT); change(&mut body); body };
        let native = |change: &dyn Fn(&mut Value)| { let mut body = native_result(); change(&mut body); body };

        // Every limit is inclusive.
        assert_eq!(report(&state, event(&|body| {
            body["event"] = sized(MAX_EVENT_BYTES);
            body["scene_id"] = json!("s".repeat(256));
            body["title"] = json!("题".repeat(200));
            body["summary"] = json!("s".repeat(8_000));
        })).await.unwrap(), json!({"delivered":true}));
        assert_eq!(heart.next()["result"]["title"], "题".repeat(200));
        report(&state, native(&|body| body["event"] = sized(MAX_EVENT_BYTES))).await.unwrap();
        heart.next();

        let limit = format!("event is {} bytes, the limit is {MAX_EVENT_BYTES}", MAX_EVENT_BYTES + 1);
        for (body, reason) in [
            (event(&|body| body["extra"] = json!(1)), "unknown field `extra`"),
            (event(&|body| body["executor"] = json!("codex")), "unknown field `executor`"),
            (native(&|body| body["extra"] = json!(1)), "unknown field `extra`"),
            (event(&|body| { body.as_object_mut().unwrap().remove("summary"); }), "missing field `summary`"),
            (event(&|body| { body.as_object_mut().unwrap().remove("event"); }), "missing field `event`"),
            (event(&|body| body["event"] = Value::Null), "event must be a JSON object"),
            (event(&|body| body["event"] = json!([envelope(EVENT)])), "event must be a JSON object"),
            (native(&|body| body["event"] = json!("decision_made")), "event must be a JSON object"),
            (event(&|body| body["event"] = sized(MAX_EVENT_BYTES + 1)), limit.as_str()),
            (native(&|body| body["event"] = sized(MAX_EVENT_BYTES + 1)), limit.as_str()),
            (event(&|body| body["scene_id"] = json!("")), "scene_id must be 1 to 256 bytes"),
            (event(&|body| body["scene_id"] = json!("s".repeat(257))), "scene_id must be 1 to 256 bytes"),
            (event(&|body| body["event_id"] = json!("")), "event_id must be a lowercase hyphenated UUID"),
            (event(&|body| body["event_id"] = json!("agent_codex_session:turn")), "event_id must be a lowercase hyphenated UUID"),
            (event(&|body| body["event_id"] = json!(EVENT.to_uppercase())), "event_id must be a lowercase hyphenated UUID"),
            (event(&|body| body["event_id"] = json!(EVENT.replace('-', ""))), "event_id must be a lowercase hyphenated UUID"),
            (event(&|body| body["event_id"] = json!(format!("{EVENT}\n{EVENT}"))), "event_id must be a lowercase hyphenated UUID"),
            (event(&|body| body["title"] = json!("题".repeat(201))), "title must not exceed 200 characters"),
            (event(&|body| body["summary"] = json!("s".repeat(8_001))), "summary must not exceed 8000 bytes"),
            (json!([work_event(EVENT)]), "Invalid Work event"),
        ] {
            let (status, answer) = report(&state, body).await.unwrap_err();
            assert_eq!(status, StatusCode::BAD_REQUEST, "{reason}");
            assert!(answer["error"].as_str().unwrap().contains(reason), "{answer} should say: {reason}");
        }
        let denied = publish_result(State(state.clone()), HeaderMap::new(), Json(work_event(EVENT))).await.unwrap_err();
        assert_eq!(denied.0, StatusCode::UNAUTHORIZED);
        assert!(heart.idle());
        // A refused event is not remembered as delivered.
        assert_eq!(delivered_events(&root.join("state/work-events-delivered")), [EVENT]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn heart_refusing_a_report_is_a_conflict_the_desktop_retries() {
        let root = test_root();
        let mut heart = Heart::start().await;
        let state = work_state(&root, &heart);
        heart.status.store(500, Ordering::SeqCst);
        let mut native = native_result();
        native["event"] = envelope(EVENT);
        // Portal tries Heart three times, two and four seconds apart, before it gives up.
        let (event, native) = tokio::join!(report(&state, work_event(EVENT)), report(&state, native));
        for (status, answer) in [event.unwrap_err(), native.unwrap_err()] {
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(answer, json!({"error":"Heart did not accept the Work result"}));
        }
        while !heart.idle() {}
        // Heart never took the event, so it is not remembered: the desktop's retry reaches Heart.
        heart.status.store(202, Ordering::SeqCst);
        assert_eq!(report(&state, work_event(EVENT)).await.unwrap(), json!({"delivered":true}));
        assert_eq!(heart.next()["task_id"], EVENT);
        assert!(heart.idle());
        std::fs::remove_dir_all(root).unwrap();
    }
}
