//! A check is an observation, never a completion receipt or permission decision.
use super::{authorize, callback_response, failure, WorkResult, WorkState};
use axum::{extract::State, http::HeaderMap, http::StatusCode, Json};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    Input,
    Approval,
    Child,
    Silent,
    Offline,
    Unconfirmed,
    Review,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Check {
    item_id: String,
    event_id: String,
    scene_id: String,
    kind: Reason,
    task_id: Option<String>,
    turn_id: Option<String>,
    launch_id: Option<String>,
    result_id: Option<String>,
    plan_version: Option<u64>,
    since: Option<u64>,
}

impl Check {
    fn valid(&self) -> bool {
        let task = self.task_id.as_deref().unwrap_or("");
        let id = |text: &str| {
            !text.is_empty()
                && text.len() <= 320
                && text
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':'))
        };
        let turn = |text: &str| id(text) && (text == task || text.starts_with(&format!("{task}:")));
        self.item_id
            .strip_prefix("work_")
            .is_some_and(|s| Uuid::parse_str(s).is_ok())
            && self
                .event_id
                .strip_prefix(&format!("{}:check:", self.item_id))
                .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            && !self.scene_id.is_empty()
            && self.scene_id.len() <= 256
            && self
                .task_id
                .as_ref()
                .is_none_or(|s| (s.starts_with("sub_") || s.starts_with("agent_")) && id(s))
            && self.turn_id.as_deref().is_none_or(turn)
            && self.result_id.as_deref().is_none_or(turn)
            && match self.kind {
                Reason::Review => {
                    self.task_id.is_some()
                        && self.result_id.is_some()
                        && self.plan_version.is_some_and(|v| v > 0)
                }
                Reason::Unconfirmed => self.launch_id.as_deref().is_some_and(id),
                _ => self.task_id.is_some(),
            }
    }

    fn summary(&self) -> String {
        let action = match self.kind {
            Reason::Input => "An executor is waiting for input. Check the current question before replying.",
            Reason::Approval => "An executor is waiting for approval. Use the original permission flow. A chat reply is not authorization.",
            Reason::Child => "A subtask being awaited has no recent activity. Check its status without assuming failure.",
            Reason::Silent => "No recent activity was observed. Check the original run without assuming failure.",
            Reason::Offline => "The expected turn could not be verified. Check its original receipt.",
            Reason::Unconfirmed => "Dispatch remains unconfirmed. Check the original dispatch before taking any further action.",
            Reason::Review => "An accepted review assignment still needs a conclusion. Verify the original delivery and current plan before reviewing.",
        };
        let lookup = json!({"operation":"task.get","id":self.item_id});
        let handoff = crate::heart_callback::sbs_handoff(
            Some(&self.scene_id),
            &format!("portal_work {lookup}"),
        );
        format!("Work check. {action} Do not resubmit, cancel, or approve automatically.{handoff}")
    }
}

pub(super) async fn publish(
    State(state): State<WorkState>,
    headers: HeaderMap,
    Json(check): Json<Check>,
) -> WorkResult {
    authorize(&state, &headers)?;
    if !check.valid() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"Invalid Work check"})),
        ));
    }
    let result = json!({
        "kind":"work_check", "scene_id":check.scene_id, "item_id":check.item_id,
        "event_id":check.event_id, "check":check,
    });
    let receipt = state
        .host
        .deliver_work_result(
            headers
                .get("x-work-submission")
                .and_then(|id| id.to_str().ok()),
            check.event_id.clone(),
            result,
            check.summary(),
        )
        .await
        .map_err(failure)?;
    callback_response(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_is_bound_to_the_item_and_original_turn() {
        let item = "work_12345678-1234-1234-1234-123456789abc";
        let mut check: Check = serde_json::from_value(json!({
            "item_id": item, "event_id":format!("{item}:check:{}", "a".repeat(64)),
            "scene_id":"scene", "kind":"silent", "task_id":"agent_codex_session",
            "turn_id":"agent_codex_session:one"
        }))
        .unwrap();
        assert!(check.valid());
        check.kind = Reason::Review;
        assert!(!check.valid());
        check.plan_version = Some(2);
        check.result_id = Some("agent_codex_session:one".into());
        assert!(check.valid());
        check.result_id = Some("agent_codex_other:one".into());
        assert!(!check.valid());
        check.kind = Reason::Unconfirmed;
        check.result_id = None;
        check.turn_id = None;
        check.task_id = None;
        check.launch_id = Some("initial".into());
        assert!(check.valid());
        check.event_id = "agent_codex_session:one".into();
        assert!(!check.valid());
    }
}
