//! Desktop Work uses the same ToolHost, session ledger, policy and callbacks as Being tools.
mod checks;
use super::{ledger::{LedgerTaskStatus, TaskRecord}, SubagentManager};
use super::profiles::RequestedModel;
use crate::tools::ToolHost;
use anyhow::{Context, Result};
use axum::{body::Body, extract::{Path, Query, State}, http::{HeaderMap, StatusCode}, routing::post, Json, Router};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::{HashMap, HashSet}, fs::{self, OpenOptions}, io::{ErrorKind, Write}, path::{Path as FsPath, PathBuf}, sync::Arc, time::Duration};
use subtle::ConstantTimeEq;
use tokio::{io::AsyncWriteExt, sync::Mutex};
use uuid::Uuid;

const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const MAX_FILE_BYTES: usize = 128 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SubmittedImage { name: String, media_type: String, data: String }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Relocation {
    pub path: PathBuf,
    pub object: String,
    pub subject: String,
    pub revision: i64,
}

#[derive(Default)]
pub(crate) struct WorkSubmission {
    pub access: Option<std::sync::Arc<crate::tools::exec::TaskAccess>>,
    pub images: Vec<WorkImage>,
    pub defer_callback: bool,
    pub(super) model: RequestedModel,
    pub(super) relocation: Option<Relocation>,
}

pub(crate) struct WorkImage { name: String, extension: String, bytes: Vec<u8> }

impl WorkImage {
    pub(super) fn pi_content(&self) -> Value {
        let subtype = if self.extension == "jpg" { "jpeg" } else { &self.extension };
        json!({"type":"image", "mimeType":format!("image/{subtype}"), "data":STANDARD.encode(&self.bytes)})
    }

    pub(crate) fn submission_identity(&self) -> Value {
        use sha2::{Digest, Sha256};
        json!([self.name, self.extension, format!("{:x}", Sha256::digest(&self.bytes))])
    }
}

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
    pub(crate) async fn retry_work(self: &Arc<Self>, id: &str, mut submission: WorkSubmission) -> Result<Value> {
        let task = self.work_task(id).await?;
        anyhow::ensure!(!task.status().is_open() && task.status() != LedgerTaskStatus::Done, "只能重试未成功结束的任务");
        let file = self.config.resolved_state_dir().join(format!("task-{id}.jsonl"));
        let text = tokio::fs::read_to_string(file).await.context("无法读取原始运行指令")?;
        let original = text.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|row| row["kind"] == "started").context("找不到原始运行指令")?;
        let brief = original["input"].as_str().context("找不到原始运行指令")?;
        let message = task.user_message.as_deref().unwrap_or(brief);
        if let Some(records) = original.get("attachments").filter(|value| !value.is_null()) {
            let directory = self.config.resolved_state_dir().join(format!("task-{id}-attachments"));
            for StoredImage { name, file } in serde_json::from_value::<Vec<StoredImage>>(records.clone())? {
                let (index, extension) = file.split_once('.').context("附件记录无效")?;
                anyhow::ensure!(!index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit()) &&
                    matches!(extension, "png" | "jpg" | "gif" | "webp"), "附件记录无效");
                submission.images.push(WorkImage { name, extension: extension.into(), bytes: tokio::fs::read(directory.join(file)).await.context("原始附图无法读取")? });
            }
        }
        self.continue_or_retry_task(id, message, submission, Some(brief)).await
    }

    pub async fn continue_work(self: &Arc<Self>, id: &str, message: &str) -> Result<Value> {
        self.continue_stateless(id, message, WorkSubmission::default()).await
    }

    pub(super) async fn continue_stateless(self: &Arc<Self>, id: &str, message: &str, submission: WorkSubmission) -> Result<Value> {
        let (parent, brief) = self.continuation(id, message).await?;
        let receipt = self.spawn_work(super::SpawnRequest {
            brief, session: parent.session.clone(), workdir: Some(parent.workdir.clone()), scene_id: parent.scene_id.clone(),
            budget: self.default_budget(), model: None, thinking: None,
        }, Some((&parent, message)), submission).await?;
        Ok(receipt.to_json())
    }
    async fn continuation(&self, id: &str, message: &str) -> Result<(TaskRecord, String)> {
        anyhow::ensure!(!message.trim().is_empty() && message.len() <= 16_000, "请输入 1–16000 字节的消息");
        let (parent, chain) = {
            let ledger = self.ledger.lock().await;
            let parent = self.owned_task(&ledger, id).context("任务不存在或已过期")?.clone();
            anyhow::ensure!(!parent.status().is_open(), "任务仍在执行，请等待完成后继续对话");
            // Follow ancestry, not session names: Being may reuse the default session for unrelated work.
            let mut chain = vec![parent.clone()];
            while let Some(previous) = chain.last().and_then(|t| t.parent_task_id.as_deref()).and_then(|id| self.owned_task(&ledger, id)) {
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
struct WorkState {
    host: ToolHost,
    token: String,
    uploads: Arc<Mutex<HashMap<Uuid, UploadedFile>>>,
}

struct UploadedFile { directory: PathBuf, filename: String, scene_id: String, bytes: usize }
impl Drop for UploadedFile {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.directory); }
}

#[derive(Default)]
struct StagedFiles { directory: Option<PathBuf> }
impl StagedFiles {
    fn keep(mut self) { self.directory = None; }
}
impl Drop for StagedFiles {
    fn drop(&mut self) {
        if let Some(directory) = &self.directory { let _ = fs::remove_dir_all(directory); }
    }
}

#[derive(Deserialize)]
struct UploadQuery { filename: String, scene_id: String }

async fn upload_file(State(state): State<WorkState>, Query(query): Query<UploadQuery>, headers: HeaderMap, body: Body) -> WorkResult {
    authorize(&state, &headers)?;
    if headers.get("content-type").and_then(|value| value.to_str().ok()) != Some("application/octet-stream") {
        return Err((StatusCode::UNSUPPORTED_MEDIA_TYPE, Json(json!({"error":"附件必须使用二进制上传。"}))));
    }
    let filename = query.filename.trim();
    if filename.is_empty() || filename.len() > 240 || matches!(filename, "." | "..")
        || filename.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*']) || filename.chars().any(char::is_control)
        || query.scene_id.is_empty() || query.scene_id.len() > 256 {
        return Err((StatusCode::BAD_REQUEST, Json(json!({"error":"文件名或来源对话无效。"}))));
    }
    let receipt = Uuid::new_v4();
    let directory = std::env::temp_dir().join(format!("portal-work-upload-{receipt}"));
    let mut builder = tokio::fs::DirBuilder::new();
    #[cfg(unix)] { builder.mode(0o700); }
    builder.create(&directory).await.map_err(failure)?;
    let mut upload = UploadedFile { directory, filename: filename.into(), scene_id: query.scene_id, bytes: 0 };
    let mut file = tokio::fs::File::create(upload.directory.join("content")).await.map_err(failure)?;
    let mut chunks = body.into_data_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(failure)?;
        upload.bytes += chunk.len();
        if upload.bytes > MAX_FILE_BYTES {
            return Err((StatusCode::PAYLOAD_TOO_LARGE, Json(json!({"error":"单个附件不能超过 128 MiB。"}))));
        }
        file.write_all(&chunk).await.map_err(failure)?;
    }
    if upload.bytes == 0 {
        return Err((StatusCode::BAD_REQUEST, Json(json!({"error":"不能上传空文件。"}))));
    }
    file.flush().await.map_err(failure)?;
    drop(file);
    state.uploads.lock().await.insert(receipt, upload);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(15 * 60)).await;
        state.uploads.lock().await.remove(&receipt);
    });
    Ok(Json(json!({"receipt_id":receipt.to_string()})))
}

async fn attach_files(state: &WorkState, receipts: &[String], scene: &str, workdir: &str, mut message: String) -> Result<(String, StagedFiles)> {
    if receipts.is_empty() { return Ok((message, StagedFiles::default())); }
    let receipts = receipts.iter().map(|receipt| Uuid::parse_str(receipt)).collect::<std::result::Result<Vec<_>, _>>()
        .context("附件上传凭据无效，请重新上传。")?;
    let workdir = state.host.subagent.resolve_workdir(Some(workdir)).await?;
    let folder = format!("portal-inputs-{}", Uuid::new_v4());
    let uploads = {
        let mut uploads = state.uploads.lock().await;
        let mut unique = HashSet::new();
        for receipt in &receipts {
            anyhow::ensure!(unique.insert(receipt) && uploads.get(receipt).is_some_and(|file| file.scene_id == scene),
                "附件上传凭据已失效或不属于当前对话，请重新上传。");
        }
        receipts.iter().map(|receipt| uploads.remove(receipt).expect("validated upload receipt")).collect::<Vec<_>>()
    };
    message.push_str("\n\n已上传的本地文件。按下列路径使用工具读取，只返回完成本轮所需的小段内容。视频需按需要提取带时间点的画面或文本；无法读取画面时请明确说明。修改原件前先复制。\n");
    for (index, file) in uploads.iter().enumerate() {
        let path = format!("{folder}/{}-{}", index + 1, file.filename);
        message.push_str(&format!("{}\n", json!({ "path": path, "bytes": file.bytes })));
    }
    anyhow::ensure!(message.len() <= 16_000, "任务说明和文件引用超过 16000 字节，请缩短说明或分批提交。");
    let directory = workdir.join(folder);
    tokio::fs::create_dir(&directory).await?;
    let staged = StagedFiles { directory: Some(directory.clone()) };
    for (index, file) in uploads.iter().enumerate() {
        let target = directory.join(format!("{}-{}", index + 1, file.filename));
        tokio::fs::copy(file.directory.join("content"), &target).await?;
    }
    Ok((message, staged))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FollowUp {
    message: String,
    #[serde(default)]
    defer_callback: bool,
    relocation: Option<Relocation>,
    #[serde(default, rename = "modelSelection")]
    model: RequestedModel,
    #[serde(default)]
    attachments: Vec<SubmittedImage>,
    #[serde(default)]
    file_receipts: Vec<String>,
}
impl FollowUp {
    async fn with_file_paths(state: &WorkState, id: &str, receipts: &[String], message: String) -> Result<(String, StagedFiles)> {
        if receipts.is_empty() { return Ok((message, StagedFiles::default())); }
        let task = state.host.subagent.work_task(id).await?;
        let scene = task.scene_id.as_deref().context("此会话没有来源对话。请在当前对话创建执行会话后上传文件。")?;
        attach_files(state, receipts, scene, &task.workdir, message).await
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewWork {
    brief: String,
    #[serde(default, rename = "modelSelection")]
    model: RequestedModel,
    workdir: String,
    scene_id: String,
    #[serde(default)]
    attachments: Vec<SubmittedImage>,
    #[serde(default)]
    file_receipts: Vec<String>,
    #[serde(default)]
    defer_callback: bool,
}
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
    workflow: Option<WorkflowResult>,
    receipt: Option<WorkReceipt>,
}

// A notification can represent a handoff. Its event id is not a readable turn id.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WorkReceipt {
    item_id: String,
    result_id: String,
    outcome: WorkOutcome,
}

#[derive(Deserialize, Serialize, Copy, Clone)]
#[serde(rename_all = "snake_case")]
enum WorkOutcome {
    ProgressOnly,
    NeedsInput,
    NoOutput,
    Delivery,
    Review,
    Finished,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WorkflowResult {
    work_id: String,
    review_task_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnsweredQuestion {
    item_id: String,
    question_id: String,
    scene_id: String,
    task_id: String,
}
type WorkResult = std::result::Result<Json<Value>, (StatusCode, Json<Value>)>;
fn failure(error: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    let message = error.to_string();
    tracing::warn!(reason=crate::tools::failure_kind(&message), "Local Work request failed");
    (StatusCode::CONFLICT, Json(json!({"error": message})))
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
        let existing = state.host.subagent.owned_tasks(&ledger).find(|row| row.session == session && row.parent_task_id.is_none());
        if let Some(task) = existing {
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
    let (launch, file) = match headers.get("x-work-launch") {
        Some(value) => {
            let launch = value.to_str().ok().and_then(|value| uuid::Uuid::parse_str(value).ok())
                .ok_or_else(|| (StatusCode::BAD_REQUEST, Json(json!({"error":"Invalid Work launch"}))))?;
            let file = dispatch_dir(&state).join(launch.to_string());
            if !claim_dispatch(&file, "admitted").map_err(failure)? {
                let session = format!("work-{launch}");
                let ledger = state.host.subagent.ledger.lock().await;
                if let Some(task) = state.host.subagent.owned_tasks(&ledger).find(|row| row.session == session && row.parent_task_id.is_none()) {
                    let mut receipt = json!({"task_id":task.task_id, "session":session, "status":task.status()});
                    if let Some(model) = &task.model_selection { receipt["modelSelection"] = json!(model); }
                    return Ok(Json(receipt));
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
    let reply = match attach_files(&state, &body.file_receipts, &body.scene_id, &body.workdir, body.brief).await {
        Ok((brief, staged)) => {
            let access = headers.get("x-work-submission").and_then(|id| {
                state.host.subagent.handler().permissions()?.chats.delegated(id.to_str().ok()?, &body.scene_id)
            });
            let reply = state.host.call_with_submission("portal_subagent_spawn", json!({"brief":brief, "workdir":body.workdir, "scene_id":body.scene_id, "session":format!("work-{launch}")}), Some(&body.scene_id),
                WorkSubmission { access, images, defer_callback: body.defer_callback, model: body.model, relocation: None }).await;
            if reply.as_ref().is_ok_and(|result| result["isError"] != true) { staged.keep(); }
            reply
        }
        Err(error) => Err(error),
    };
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
    if body.relocation.is_some() && (!images.is_empty() || !body.file_receipts.is_empty() || !matches!(body.model, RequestedModel::Inherit)) {
        return Err(failure("A folder change accepts only the reviewed remaining steps"));
    }
    let (message, staged) = FollowUp::with_file_paths(&state, &id, &body.file_receipts, body.message).await.map_err(failure)?;
    let result = state.host.call_with_submission("portal_subagent_control", json!({"action":"continue", "task_id":id, "message":message}), None,
        WorkSubmission { images, model: body.model, relocation: body.relocation, defer_callback: body.defer_callback, ..Default::default() }).await.map_err(failure)?;
    if result["isError"] == true { return Err((StatusCode::CONFLICT, Json(result))); }
    staged.keep();
    let receipt: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap_or("")).map_err(failure)?;
    Ok(Json(receipt))
}

async fn pause_for_move(State(state): State<WorkState>, Path(id): Path<String>, headers: HeaderMap) -> WorkResult {
    authorize(&state, &headers)?;
    state.host.subagent.pause_for_move(&id).await.map_err(failure)?;
    Ok(Json(json!({"task_id":id})))
}

async fn cancel(State(state): State<WorkState>, Path(id): Path<String>, headers: HeaderMap) -> WorkResult {
    authorize(&state, &headers)?;
    let result = state.host.call_with_scene("portal_subagent_control", json!({"action":"cancel", "task_id":id}), None).await.map_err(failure)?;
    if result["isError"] == true { Err((StatusCode::CONFLICT, Json(result))) } else { Ok(Json(result)) }
}
async fn steer(State(state): State<WorkState>, Path(id): Path<String>, headers: HeaderMap, Json(body): Json<FollowUp>) -> WorkResult {
    authorize(&state, &headers)?;
    if body.relocation.is_some() || !matches!(body.model, RequestedModel::Inherit) {
        return Err((StatusCode::BAD_REQUEST, Json(json!({"error":"Cannot switch models during a running turn"}))));
    }
    let images = image_bytes(body.attachments).map_err(|error| (StatusCode::BAD_REQUEST, Json(json!({"error":error.to_string()}))))?;
    let (message, staged) = FollowUp::with_file_paths(&state, &id, &body.file_receipts, body.message).await.map_err(failure)?;
    // The running task may use the files even if its acknowledgement times out.
    staged.keep();
    let result = state.host.call_with_submission("portal_subagent_control", json!({"action":"steer", "task_id":id, "message":message}), None, WorkSubmission { images, ..Default::default() }).await.map_err(failure)?;
    if result["isError"] == true { Err((StatusCode::CONFLICT, Json(result))) } else { Ok(Json(result)) }
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Retry {
    #[serde(default)]
    defer_callback: bool,
    #[serde(default, rename = "modelSelection")]
    model: RequestedModel,
}

async fn retry(State(state): State<WorkState>, Path(id): Path<String>, headers: HeaderMap, body: axum::body::Bytes) -> WorkResult {
    authorize(&state, &headers)?;
    let retry = if body.is_empty() { Retry::default() } else {
        serde_json::from_slice::<Retry>(&body)
            .map_err(|_| (StatusCode::BAD_REQUEST, Json(json!({"error":"Invalid Work retry request"}))))?
    };
    let result = state.host.call_with_submission("portal_subagent_control", json!({"action":"retry", "task_id":id}), None,
        WorkSubmission { model: retry.model, defer_callback: retry.defer_callback, ..Default::default() }).await.map_err(failure)?;
    if result["isError"] == true { return Err((StatusCode::CONFLICT, Json(result))); }
    let receipt: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap_or("")).map_err(failure)?;
    Ok(Json(receipt))
}
fn callback_response(receipt: crate::heart_callback::Receipt) -> WorkResult {
    use crate::heart_callback::Receipt;
    match receipt {
        Receipt::Accepted => Ok(Json(json!({"delivered":true}))),
        Receipt::Rejected => Err((StatusCode::UNPROCESSABLE_ENTITY, Json(json!({"delivered":false})))),
        Receipt::Unknown => Err((StatusCode::GATEWAY_TIMEOUT, Json(json!({"unconfirmed":true})))),
    }
}
async fn publish_result(State(state): State<WorkState>, headers: HeaderMap, Json(body): Json<NativeResult>) -> WorkResult {
    authorize(&state, &headers)?;
    let valid_task = match body.executor.as_str() {
        "codex" | "deepseek" | "agv" | "claude" | "gemini" => {
            body.task_id.starts_with(&format!("agent_{}_", body.executor))
        }
        "internal" if body.workflow.is_some() => body.task_id.starts_with("sub_"),
        _ => false,
    };
    let valid_workflow = body.workflow.as_ref().is_none_or(|workflow|
        workflow.work_id.strip_prefix("work_").is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
            && (body.event_id == format!("{}:workflow", body.task_id)
                || (body.executor == "internal" && workflow.review_task_id.is_none()
                    && body.event_id.strip_prefix(&format!("{}:supplement:", body.task_id))
                        .and_then(|id| id.strip_suffix(":workflow"))
                        .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())))
            && workflow.review_task_id.as_ref().is_none_or(|id| id.len() <= 170 && (id.starts_with("sub_") || id.starts_with("agent_"))));
    let valid_status = matches!(body.status.as_str(), "done" | "failed" | "interrupted" | "timeout" | "budget_exhausted")
        || (body.workflow.is_some() && body.status == "cancelled");
    let valid_receipt = body.receipt.as_ref().is_none_or(|receipt| {
        let id = &receipt.result_id;
        let belongs_to = |task: &str| id == task || id.starts_with(&format!("{task}:"));
        let reviewer = body.workflow.as_ref().and_then(|flow| flow.review_task_id.as_deref());
        receipt.item_id.strip_prefix("work_").is_some_and(|id| Uuid::parse_str(id).is_ok())
            && body.workflow.as_ref().is_none_or(|flow| flow.work_id == receipt.item_id)
            && id.len() <= 320
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':'))
            && (belongs_to(&body.task_id) || reviewer.is_some_and(belongs_to))
            && (body.workflow.is_some() || body.event_id == *id || body.event_id == format!("{id}:being-review"))
    });
    if !valid_task || !valid_workflow || !valid_status || !valid_receipt ||
        !body.event_id.starts_with(&format!("{}:", body.task_id)) || body.event_id.len() > 320 ||
        body.scene_id.is_empty() || body.scene_id.len() > 256 || body.summary.len() > 8_000
    {
        return Err((StatusCode::BAD_REQUEST, Json(json!({"error":"Invalid Work result"}))));
    }
    let lookup = if let Some(receipt) = &body.receipt {
        json!({"operation":"delivery.get","id":receipt.result_id})
    } else if let Some(workflow) = &body.workflow {
        json!({"operation":"delivery.for-task","id":workflow.work_id})
    } else {
        // Direct external sessions have one event per turn, even after a later send.
        let turn_id = body.event_id.strip_suffix(":being-review").unwrap_or(&body.event_id);
        json!({"operation":"run.history","input":{"task_id":body.task_id,"turn_id":turn_id}})
    };
    let summary = if let Some(receipt) = &body.receipt {
        let next = match receipt.outcome {
            WorkOutcome::ProgressOnly => "Progress only. Check whether this turn still needs continuation. If authorized, continue the original session once with run.send.",
            WorkOutcome::NeedsInput => "Input required. Resolve the open question before continuing.",
            WorkOutcome::NoOutput => "No usable output. Check the tool results and report the unresolved issue.",
            WorkOutcome::Delivery => "Delivery available. Verify the evidence before reporting it.",
            WorkOutcome::Review => "Review requested. Follow the review instructions for this version.",
            WorkOutcome::Finished => "Check the execution outcome before reporting it.",
        };
        let current = json!({"operation":"task.get","id":receipt.item_id});
        let handoff = crate::heart_callback::sbs_handoff(Some(&body.scene_id),
            &format!("portal_work {lookup} and check portal_work {current} before acting"));
        format!("Work {}: {}. {next} Do not repeat work already handled.{handoff}", body.executor, body.status)
    } else {
        format!("Work {}: {}{}", body.executor, body.status,
            crate::heart_callback::sbs_handoff(Some(&body.scene_id), &format!("portal_work {lookup}")))
    };
    let mut result = json!({
        "kind": "subagent", "task_id": body.task_id, "scene_id": body.scene_id, "executor": body.executor,
        "brief": body.title, "status": body.status, "result": body.summary, "event_id": body.event_id, "truncated": true,
    });
    if let Some(workflow) = body.workflow { result["workflow"] = json!(workflow); }
    if let Some(receipt) = body.receipt { result["receipt"] = json!(receipt); }
    callback_response(state.host.deliver_work_result(headers.get("x-work-submission").and_then(|id| id.to_str().ok()), body.event_id, result, summary).await.map_err(failure)?)
}

async fn publish_question_answer(State(state): State<WorkState>, headers: HeaderMap, Json(body): Json<AnsweredQuestion>) -> WorkResult {
    authorize(&state, &headers)?;
    if !body.item_id.strip_prefix("work_").is_some_and(|id| Uuid::parse_str(id).is_ok()) || Uuid::parse_str(&body.question_id).is_err() ||
        !(body.task_id.starts_with("sub_") || body.task_id.starts_with("agent_")) ||
        body.task_id.len() > 170 || !body.task_id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')) ||
        body.scene_id.is_empty() || body.scene_id.len() > 256
    {
        return Err((StatusCode::BAD_REQUEST, Json(json!({"error":"Invalid Work question event"}))));
    }
    let event_id = format!("{}:question:{}", body.item_id, body.question_id);
    let lookup = json!({"item_id": body.item_id});
    let continuation = json!({"task_id": body.task_id, "question_id": body.question_id, "scene_id": body.scene_id});
    let summary = format!("事项阻塞问题已答复。SBS: 在来源场景 {} 用 portal_work 的 task.detail（input={}）读取问题 {} 的答复。如果可以继续，用 portal_work 的 run.send（input={}，另填 message）续跑原会话。客户端会带入原运行已保存的阻塞问题答复。如果还有未答复的阻塞问题，或原运行已变化，向用户报告当前状态。", body.scene_id, lookup, body.question_id, continuation);
    let result = json!({
        "kind": "work_question_answered", "scene_id": body.scene_id, "task_id": body.task_id,
        "item_id": body.item_id, "question_id": body.question_id, "event_id": event_id,
    });
    callback_response(state.host.deliver_work_result(headers.get("x-work-submission").and_then(|id| id.to_str().ok()), event_id, result, summary).await.map_err(failure)?)
}

#[derive(serde::Deserialize)]
#[serde(tag="action", rename_all="camelCase", deny_unknown_fields)]
enum PermissionCommand {
    BeginChat { scene:String, summary:String, plan:Option<String>, confirmed:Option<String> },
    TaskFile { id:String, scene:String, path:PathBuf, registration:bool },
    EndChat { id:String },
    Settings,
    Workspace,
    ImportWorkspaceFile(crate::permissions::WorkspaceImport),
    CommitWorkspace { id:String, revision:i64, entry:crate::permissions::Entry },
    Inspect { path: PathBuf },
    Resource { path: PathBuf },
    Devices { task: Option<String> },
    SystemCopy { id:String, revision:i64, capability:crate::permissions::Capability, path:PathBuf },
    ChangeDevice { revision:i64, change:crate::permissions::DeviceChange },
    Shutdown,
    AccessMode,
    RevokeSandbox { id: String },
    ChangeAccessMode { revision:i64, full:bool },
    SetCommands { enabled:bool },
    LocalTools { kind: String },
    SetLocalTool { kind:String, id:String, revision:i64, enabled:bool },
    SetKitTools { id:String, revision:i64, enabled:bool, tools:Vec<String> },
    SetGrantBlocked { id:String, revision:i64, blocked:bool },
    Save { revision:i64, entries:Vec<crate::permissions::Entry> },
    Grants,
    Revoke { id:String, revision:i64 },
    Waiting,
    Review { id:String, revision:i64, copy: Option<super::approval::CopyDecision> },
}

async fn permissions(State(state):State<WorkState>, headers:HeaderMap, Json(command):Json<PermissionCommand>) -> WorkResult {
    authorize(&state,&headers)?;
    let manager=&state.host.subagent;
    let handler=manager.handler();
    let store=handler.permissions().ok_or_else(||failure("Managed permissions unavailable"))?;
    if headers.get("x-portal-subject").and_then(|h|h.to_str().ok())!=Some(store.subject()) {
        return Err(failure("Portal account changed"));
    }
    let value=match command {
        PermissionCommand::BeginChat{scene,summary,plan,confirmed}=>{
            let disabled = crate::tools::disabled_devices_for(&summary, store);
            let id = store.chats.begin_submission(scene,summary,plan,confirmed).map_err(failure)?;
            json!({"id":id, "disabledDevices":disabled})
        },
        PermissionCommand::TaskFile{id,scene,path,registration}=>{
            let (access,summary)=store.chats.task_access(&id,&scene).ok_or_else(||failure("Submission ended"))?;
            let file=path.canonicalize().map_err(failure)?;
            store.check_path(&file).map_err(failure)?;
            let decision=store.evaluate_mode(&file,crate::permissions::Impact::Read,store.access_mode().full).map_err(failure)?;
            if decision==Some(crate::permissions::Decision::Deny) {return Err(failure("File access prohibited"));}
            let allowed=if registration {
                // An explicitly named project can be recorded, but this does not grant any I/O.
                file.is_dir() && store.project_candidate(&file).map_err(failure)?
                    && crate::tools::exec::ProjectDirectory::mentioned(&file,&summary)==Some(file.as_path())
            } else {
                file.is_file() && !crate::tools::file::sensitive_read(&manager.portal_config,&file).map_err(failure)?
                    && (store.access_mode().full || access.covers_file(store,&scene,&file,crate::permissions::Impact::Read).await.map_err(failure)?)
            };
            json!({"allowed":allowed && store.chats.active(&id)})
        },
        PermissionCommand::EndChat{id}=>{store.chats.end(&id);json!({})},
        PermissionCommand::Workspace=>{
            let (revision,entry)=store.workspace(&manager.portal_config.security.workspace_root).map_err(failure)?;
            json!({"revision":revision,"entry":entry,"dedicated":store.is_dedicated(&entry.path)})
        }
        PermissionCommand::CommitWorkspace{id,revision,entry}=>{
            store.commit_workspace(&manager.portal_config.security.workspace_root,&id,revision,entry).map_err(failure)?;
            json!({})
        }
        PermissionCommand::Settings=>{
            let (revision,entries)=store.settings().map_err(failure)?;
            json!({"revision":revision,"entries":entries})
        }
        PermissionCommand::Resource{path}=>store.resource(&path).map_err(failure)?,
        PermissionCommand::ImportWorkspaceFile(source) => {
            let config = manager.portal_config.clone();
            let handler = handler.clone();
            tokio::task::spawn_blocking(move || {
                let store = handler.permissions().context("Managed permissions unavailable")?;
                Ok::<_, anyhow::Error>(json!(store.import_workspace_file(&config, source)))
            }).await.map_err(failure)?.map_err(failure)?
        }
        PermissionCommand::SystemCopy{id,revision,capability,path}=>{
            let config = manager.portal_config.clone();
            let handler = handler.clone();
            tokio::task::spawn_blocking(move || crate::tools::system_copy::read(
                handler.permissions().ok_or_else(||anyhow::anyhow!("Managed permissions unavailable"))?, &config, &id, revision, capability, &path,
            )).await.map_err(failure)?.map_err(failure)?
        }
        PermissionCommand::Devices { task } => {
            let mut policy = json!(store.devices().map_err(failure)?);
            if let Some(id) = task {
                let tasks = store.device_tasks();
                if !tasks.contains_key(&id) { return Err(failure("Device task ended")); }
                policy["taskScenes"] = json!(tasks);
            }
            policy
        }
        PermissionCommand::ChangeDevice{revision,change}=>{
            let saved=store.change_device(revision,change).map_err(failure)?;
            state.host.notify_tools_changed();
            json!(saved)
        },
        PermissionCommand::Shutdown => {
            state.host.request_shutdown();
            json!({})
        }
        PermissionCommand::AccessMode => json!(store.access_mode()),
        PermissionCommand::RevokeSandbox{id} => store.revoke_sandbox(&id).await,
        PermissionCommand::ChangeAccessMode{ revision, full } =>
            store.change_access_mode(revision, full).await.map_err(failure)?,
        PermissionCommand::SetCommands{enabled}=>{
            state.host.set_commands(enabled);
            json!({"enabled":enabled})
        },
        PermissionCommand::LocalTools{kind}=>state.host.local_tools(&kind,None).await.map_err(failure)?,
        PermissionCommand::SetLocalTool{kind,id,revision,enabled} => state.host
            .local_tools(&kind, Some((&id, revision, crate::permissions::ToolChange::App(enabled)))).await.map_err(failure)?,
        PermissionCommand::SetKitTools{id,revision,enabled,tools} => state.host
            .local_tools("kit", Some((&id, revision, crate::permissions::ToolChange::Tools(&tools, enabled)))).await.map_err(failure)?,
        PermissionCommand::SetGrantBlocked{id,revision,blocked}=>crate::permissions::Store::stop_report(
            store.change_grant(&id,revision,Some(blocked)).map_err(failure)?).await,
        PermissionCommand::Inspect{path}=>json!(store.inspect(&path).map_err(failure)?),
        PermissionCommand::Save{revision,entries}=>{
            let (revision,exits) = store.save_rules(revision,&entries).map_err(failure)?;
            let mut report = crate::permissions::Store::stop_report(exits).await;
            report["revision"] = json!(revision);
            report
        },
        PermissionCommand::Grants=>store.saved_grants().map_err(failure)?,
        PermissionCommand::Revoke{id,revision}=>crate::permissions::Store::stop_report(
            store.change_grant(&id,revision,None).map_err(failure)?).await,
        PermissionCommand::Waiting=>manager.waiting_files(store).await.map_err(failure)?,
        PermissionCommand::Review{id,revision,copy}=>manager.resume_file(&id,revision,copy).await.map_err(failure)?,
    };
    Ok(Json(value))
}

/// Only client-managed engines publish this loopback capability; the renderer never sees it.
pub async fn start(host: ToolHost) -> Result<Option<tokio::task::JoinHandle<()>>> {
    let (Some(ready), Ok(nonce)) = (std::env::var_os("HEART_PORTAL_READY_FILE"), std::env::var("HEART_PORTAL_READY_NONCE")) else { return Ok(None); };
    if std::env::var_os("HEART_PORTAL_CLIENT_FILE").is_none() { return Ok(None); }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let state = WorkState { host, token: uuid::Uuid::new_v4().to_string(), uploads: Default::default() };
    let token = state.token.clone();
    let epoch_file = dispatch_dir(&state).join(".epoch");
    let admission = match claim_dispatch(&epoch_file, &uuid::Uuid::new_v4().to_string()).and_then(|_| fs::read_to_string(epoch_file)) {
        Ok(admission) => Some(admission),
        Err(error) => { tracing::warn!(%error, "Work dispatch admission recovery is unavailable"); None }
    };
    let builtin = state.host.subagent.uses_task_bridge() && state.host.subagent.daemon().has_builtin_runner();
    let router = Router::new()
        .route("/api/permissions", post(permissions))
        .route("/api/subagent/attachments", post(upload_file))
        .route("/api/subagent/tasks", post(create))
        .route("/api/subagent/dispatches/{launch}/resolve", post(resolve_dispatch))
        .route("/api/subagent/tasks/{id}/messages", post(follow_up))
        .route("/api/subagent/tasks/{id}/pause", post(pause_for_move))
        .route("/api/subagent/tasks/{id}/cancel", post(cancel))
        .route("/api/subagent/tasks/{id}/steer", post(steer))
        .route("/api/subagent/tasks/{id}/retry", post(retry))
        .route("/api/subagent/results", post(publish_result))
        .route("/api/work/checks", post(checks::publish))
        .route("/api/work/questions/answered", post(publish_question_answer))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_IMAGE_BYTES.div_ceil(3) * 4 + 64 * 1024))
        .with_state(state);
    let file = PathBuf::from(ready).with_file_name(".portal-work.json");
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)] { use std::os::unix::fs::OpenOptionsExt; options.mode(0o600); }
    options.open(&file)?.write_all(serde_json::to_string(&json!({"pid":std::process::id(), "nonce":nonce, "port":port, "token":token, "launchAdmission":admission, "images":true, "files":true, "steerAttachments":builtin, "modelSelection":builtin, "executorPermissions":true, "workflowCallbacks":true, "questionCallbacks":true, "workReceipts":true, "workChecks":true}))?.as_bytes())?;
    Ok(Some(tokio::spawn(async move { let _ = axum::serve(listener, router).await; })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::activity;
    use crate::{config::PortalConfig, heart_callback::HeartCallback, subagent::ledger::LedgerTaskStatus};

    #[tokio::test]
    async fn uploaded_files_are_claimed_once_in_the_source_scene() {
        let root = std::env::temp_dir().join(format!("portal-work-files-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let mut config = PortalConfig::default();
        config.security.workspace_root = root.clone();
        config.subagent.state_dir = Some(root.join("state").display().to_string());
        let state = WorkState { host: ToolHost::new(&config), token: "test-capability".into(), uploads: Default::default() };
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer test-capability".parse().unwrap());
        headers.insert("content-type", "application/octet-stream".parse().unwrap());
        let original = b"video fixture";
        let Json(upload) = upload_file(State(state.clone()), Query(UploadQuery {
            filename: "review.mp4".into(), scene_id: "scene-a".into(),
        }), headers, Body::from(original.as_slice())).await.unwrap();
        let receipts = [upload["receipt_id"].as_str().unwrap().to_string()];
        let prompt = |scene| attach_files(&state, &receipts, scene, root.to_str().unwrap(), "Review the video".into());
        assert!(prompt("scene-b").await.is_err());
        let (result, staged) = prompt("scene-a").await.unwrap();
        let file: Value = serde_json::from_str(result.lines().last().unwrap()).unwrap();
        let stored = root.join(file["path"].as_str().unwrap());
        assert_eq!(fs::read(&stored).unwrap(), original);
        assert!(!result.contains(std::str::from_utf8(original).unwrap()));
        assert!(prompt("scene-a").await.is_err());
        drop(staged);
        assert!(!stored.exists());
        fs::remove_dir_all(root).unwrap();
    }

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
            r#"for arg; do case "$arg" in @*) cp "${arg#@}" "received-image.$$.tmp" && mv "received-image.$$.tmp" received-image.png ;; esac; done"#.into(),
            "work-test-pi".into()]);
        config.subagent.model.provider = Some("openrouter".into());
        config.subagent.model.model = Some("test-model".into());
        config.subagent.model.api_key = Some("test-key".into());
        let state = WorkState { host: ToolHost::new(&config), token: "test-capability".into(), uploads: Default::default() };
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer test-capability".parse().unwrap());
        let mut sessions = Vec::new();
        let launch = uuid::Uuid::new_v4();
        let picture = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9Wl6b0sAAAAASUVORK5CYII=";
        for (index, brief) in ["First independent task", "Second independent task"].into_iter().enumerate() {
            if index == 1 { headers.insert("x-work-launch", launch.to_string().parse().unwrap()); }
            let attachments = if index == 0 { vec![SubmittedImage { name: "shot.png".into(), media_type: "image/png".into(), data: picture.into() }] } else { Vec::new() };
            let Json(receipt) = create(State(state.clone()), headers.clone(), Json(NewWork { model: RequestedModel::Inherit, brief: brief.into(), workdir: root.display().to_string(), scene_id: "desktop-main".into(), attachments, file_receipts: Vec::new(), defer_callback: index == 1 })).await.unwrap();
            let ledger = state.host.subagent.ledger.lock().await;
            let task = ledger.task(receipt["task_id"].as_str().unwrap()).unwrap();
            assert_eq!(task.scene_id.as_deref(), Some("desktop-main"));
            assert!(task.parent_task_id.is_none());
            if index == 1 { assert_eq!(task.callback, Some(super::super::ledger::LedgerCallbackState::Suppressed)); }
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
            create(State(state.clone()), headers, Json(NewWork { model: RequestedModel::Inherit, brief: "Repeated dispatch".into(), workdir: root.display().to_string(), scene_id: "desktop-main".into(), attachments: Vec::new(), file_receipts: Vec::new(), defer_callback: false }))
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
        let state = WorkState { host: ToolHost::new(&config), token: "private-work-capability".into(), uploads: Default::default() };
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
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&root).unwrap();
        let file = root.join("client");
        let handler = crate::tools::client::DesktopClientHandler {
            permissions: Some(crate::permissions::Store::open(&file, "c".repeat(64)).unwrap()),
            file,
            endpoint: format!("http://{address}"),
        };
        let host = ToolHost::new(&PortalConfig::default()).with_client_handler(std::sync::Arc::new(handler));
        host.set_callback_config(format!("http://{address}/api/callback"), "fixture-token".into(), "Test Portal".into());
        let state = WorkState { host, token: "private-work-capability".into(), uploads: Default::default() };
        let body = |executor: &str| NativeResult {
            task_id: format!("agent_{executor}_session"), event_id: format!("agent_{executor}_session:turn"),
            scene_id: "desktop-main".into(), executor: executor.into(), title: "Work title".into(),
            status: "done".into(), summary: "Work result".into(), workflow: None, receipt: None,
        };
        let denied = publish_result(State(state.clone()), HeaderMap::new(), Json(body("agv"))).await.unwrap_err();
        assert_eq!(denied.0, StatusCode::UNAUTHORIZED);
        assert!(receiver.try_recv().is_err());
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer private-work-capability".parse().unwrap());
        for executor in ["codex", "deepseek", "agv", "claude", "gemini"] {
            let Json(receipt) = publish_result(State(state.clone()), headers.clone(), Json(body(executor))).await.unwrap();
            assert_eq!(receipt["delivered"], true);
            let payload = receiver.try_recv().unwrap();
            assert_eq!(payload["task_id"], format!("agent_{executor}_session:turn"));
            assert_eq!(payload["result"]["task_id"], format!("agent_{executor}_session"));
            assert_eq!(payload["result"]["executor"], executor);
            assert_eq!(payload["result"]["scene_id"], "desktop-main");
            assert_eq!(payload["scene_id"], "desktop-main");
            assert!(payload["summary"].as_str().unwrap().contains(&format!("portal_work {}", json!({"operation":"run.history","input":{"task_id":format!("agent_{executor}_session"),"turn_id":format!("agent_{executor}_session:turn")}}))));
            assert_eq!(payload["result"]["result"], "Work result");
            assert_eq!(payload["result"]["portal_name"], "Test Portal");
            let Json(repeated) = publish_result(State(state.clone()), headers.clone(), Json(body(executor))).await.unwrap();
            assert_eq!(repeated, receipt);
            assert!(receiver.try_recv().is_err());
            let changed = NativeResult { summary: "another version".into(), ..body(executor) };
            let conflict = publish_result(State(state.clone()), headers.clone(), Json(changed)).await.unwrap_err();
            // A different payload cannot be retried under an existing event ID.
            assert_eq!(conflict.0, StatusCode::UNPROCESSABLE_ENTITY);
            let Json(original) = publish_result(State(state.clone()), headers.clone(), Json(body(executor))).await.unwrap();
            assert_eq!(original, receipt);
            assert!(receiver.try_recv().is_err());
        }
        let internal = || NativeResult { task_id: "sub_worker".into(), event_id: "sub_worker:workflow".into(), ..body("internal") };
        let invalid = publish_result(State(state.clone()), headers.clone(), Json(internal())).await.unwrap_err();
        assert_eq!(invalid.0, StatusCode::BAD_REQUEST);
        assert!(receiver.try_recv().is_err());
        let work_id = format!("work_{}", uuid::Uuid::new_v4());
        let turn = "agent_codex_session:progress";
        let progress = |id: &str| NativeResult {
            event_id: turn.into(),
            receipt: Some(WorkReceipt {
                item_id: work_id.clone(), result_id: id.into(), outcome: WorkOutcome::ProgressOnly,
            }),
            ..body("codex")
        };
        let mismatch = publish_result(State(state.clone()), headers.clone(), Json(progress("agent_codex_session:other"))).await.unwrap_err();
        assert_eq!(mismatch.0, StatusCode::BAD_REQUEST);
        assert!(receiver.try_recv().is_err());
        let _ = publish_result(State(state.clone()), headers.clone(), Json(progress(turn))).await.unwrap();
        let payload = receiver.try_recv().unwrap();
        assert_eq!(payload["result"]["receipt"]["outcome"], "progress_only");
        let summary = payload["summary"].as_str().unwrap();
        assert!(summary.contains("Progress only") && summary.contains(&work_id));
        assert!(summary.contains(&format!("portal_work {}", json!({"operation":"delivery.get","id":turn}))));
        let workflow = NativeResult {
            workflow: Some(WorkflowResult { work_id: work_id.clone(), review_task_id: Some("agent_codex_review".into()) }), ..internal()
        };
        let Json(receipt) = publish_result(State(state.clone()), headers.clone(), Json(workflow)).await.unwrap();
        assert_eq!(receipt["delivered"], true);
        let payload = receiver.try_recv().unwrap();
        assert_eq!(payload["task_id"], "sub_worker:workflow");
        assert_eq!(payload["scene_id"], "desktop-main");
        assert!(payload["summary"].as_str().unwrap().contains(&format!("portal_work {}", json!({"operation":"delivery.for-task","id":work_id}))));
        assert_eq!(payload["result"]["workflow"]["work_id"], work_id);
        let supplement = |id: &str| NativeResult {
            event_id: format!("sub_worker:supplement:{id}:workflow"),
            workflow: Some(WorkflowResult { work_id: work_id.clone(), review_task_id: None }), ..internal()
        };
        let invalid = publish_result(State(state.clone()), headers.clone(), Json(supplement("bad"))).await.unwrap_err();
        assert_eq!(invalid.0, StatusCode::BAD_REQUEST);
        let revision = uuid::Uuid::new_v4().to_string();
        let Json(sent) = publish_result(State(state.clone()), headers.clone(), Json(supplement(&revision))).await.unwrap();
        assert_eq!(sent["delivered"], true);
        assert_eq!(receiver.try_recv().unwrap()["task_id"], format!("sub_worker:supplement:{revision}:workflow"));
        assert_eq!(payload["result"]["workflow"]["review_task_id"], "agent_codex_review");
        let review = NativeResult {
            task_id: "sub_review_worker".into(),
            event_id: "sub_review_worker:workflow".into(),
            workflow: Some(WorkflowResult { work_id: work_id.clone(), review_task_id: Some("agent_codex_review".into()) }),
            receipt: Some(WorkReceipt {
                item_id: work_id.clone(), result_id: "agent_codex_review:turn".into(), outcome: WorkOutcome::NeedsInput,
            }),
            ..internal()
        };
        let _ = publish_result(State(state.clone()), headers.clone(), Json(review)).await.unwrap();
        let payload = receiver.try_recv().unwrap();
        assert!(payload["summary"].as_str().unwrap().contains("agent_codex_review:turn"));
        assert_eq!(payload["result"]["receipt"]["outcome"], "needs_input");
        let question_id = Uuid::new_v4().to_string();
        let answer = || AnsweredQuestion {
            item_id: work_id.clone(), question_id: question_id.clone(), scene_id: "desktop-main".into(), task_id: "sub_worker".into(),
        };
        let denied = publish_question_answer(State(state.clone()), HeaderMap::new(), Json(answer())).await.unwrap_err();
        assert_eq!(denied.0, StatusCode::UNAUTHORIZED);
        let Json(receipt) = publish_question_answer(State(state), headers, Json(answer())).await.unwrap();
        assert_eq!(receipt["delivered"], true);
        let payload = receiver.try_recv().unwrap();
        assert_eq!(payload["task_id"], format!("{work_id}:question:{question_id}"));
        assert_eq!(payload["scene_id"], "desktop-main");
        assert_eq!(payload["result"]["kind"], "work_question_answered");
        assert_eq!(payload["result"]["task_id"], "sub_worker");
        assert_eq!(payload["result"]["question_id"], question_id);
        assert!(payload["summary"].as_str().unwrap().contains("run.send"));
        server.abort();
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod model_tests;
