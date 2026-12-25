//! A shell process has no structured approval API. Report a likely prompt or
//! a long quiet interval as an observation, never as a decision or an exit.
use super::{HeartCallback, OutputBuffer};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Mutex;
use tokio::time::{sleep, Duration, Instant};

const PROMPT_GRACE: Duration = Duration::from_secs(5);
const QUIET: Duration = Duration::from_secs(15 * 60);

fn prompt(data: &[u8]) -> Option<&'static str> {
    // Only the final line can be a current prompt. Do not copy shell text into
    // a wake instruction (it may include secrets or untrusted model output).
    let bytes = &data[data.len().saturating_sub(512)..];
    let line = std::str::from_utf8(bytes.rsplit(|b| *b == b'\n').find(|s| !s.is_empty())?)
        .ok()?
        .trim()
        .to_ascii_lowercase();
    if matches!(
        line.as_str(),
        "waiting for approval" | "awaiting-approval" | "work_needs_approval"
    ) || ["[y/n]", "(y/n)", "[yes/no]", "(yes/no)"]
        .iter()
        .any(|suffix| line.trim_end_matches([' ', ':', '?']).ends_with(suffix))
    {
        Some("approval")
    } else if matches!(
        line.as_str(),
        "awaiting-input" | "waiting for input" | "work_needs_input"
    ) || line.starts_with("work_needs_input ")
        || line.ends_with("press enter to continue")
        || line.ends_with("press enter to continue...")
    {
        Some("input")
    } else {
        None
    }
}

fn observation(out: &OutputBuffer, now: Instant) -> Option<(&'static str, u64)> {
    let activity = out
        .last_input
        .map_or(out.last_output_at, |(_, at)| at.max(out.last_output_at));
    let quiet = now.saturating_duration_since(activity);
    if quiet < PROMPT_GRACE {
        return None;
    }
    // Do not treat the prompt before a successful write as a fresh request.
    let since = out.last_input.map_or(0, |(offset, _)| offset);
    let count = (out.total_written - since).min(out.data.len() as u64) as usize;
    let kind = prompt(&out.data[out.data.len() - count..])
        .or_else(|| (quiet >= QUIET).then_some("quiet"))?;
    Some((kind, quiet.as_secs()))
}

pub(super) async fn monitor(
    output: &Mutex<OutputBuffer>,
    killed: &AtomicBool,
    callback: &HeartCallback,
    session: &str,
    scene: Option<&str>,
) -> ! {
    let mut sent = None;
    loop {
        sleep(PROMPT_GRACE).await;
        if killed.load(Ordering::SeqCst) {
            continue;
        }
        let Some(name) = callback.portal_name() else {
            continue;
        };
        let out = output.lock().await;
        let key = (out.total_written, out.last_input.map(|(_, at)| at));
        if sent == Some(key) {
            continue;
        }
        let Some((kind, quiet)) = observation(&out, Instant::now()) else {
            continue;
        };
        let bytes = out.total_written;
        drop(out);
        sent = Some(key);
        let id = format!("{session}:check:{}", uuid::Uuid::new_v4());
        let mut event = json!({
            "source":"portal","task_id":id,
            "summary":format!("portal_exec {session} is still running. Possible wait ({kind}), {quiet}s without activity. Check portal_process poll in the originating scene. Do not infer failure, grant approval or retry from this notice."),
            "result":{"session_id":session,"task_id":session,"event_id":id,
                      "status":"running","check_only":true,"reason":kind,
                      "inactive_secs":quiet,"total_output_bytes":bytes,"portal_name":name}
        });
        if let Some(scene) = scene {
            event["scene_id"] = json!(scene);
            event["result"]["scene_id"] = json!(scene);
        }
        callback.deliver_detached(id, event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguish_prompts_from_silence_and_ignore_answered_or_historical_prompts() {
        let mut out = OutputBuffer::new(1024);
        assert_eq!(
            observation(&out, out.last_output_at + QUIET),
            Some(("quiet", 900))
        );
        out.append("awaiting-input\n");
        assert_eq!(observation(&out, out.last_output_at), None);
        assert_eq!(
            observation(&out, out.last_output_at + PROMPT_GRACE),
            Some(("input", 5))
        );
        out.last_input = Some((out.total_written, Instant::now()));
        assert_eq!(observation(&out, Instant::now() + PROMPT_GRACE), None);
        out.append("Proceed? [Y/n] ");
        assert_eq!(
            observation(&out, out.last_output_at + QUIET),
            Some(("approval", 900))
        );
        out.append("\nworking\n");
        assert_eq!(observation(&out, out.last_output_at + PROMPT_GRACE), None);
        assert_eq!(
            observation(&out, out.last_output_at + QUIET),
            Some(("quiet", 900))
        );
    }
}
