//! Background sessions a Portal shutdown stopped, kept on disk until the being has been told (S4d).
//!
//! A session the being started with `background=true` is one it let go of: Portal wakes it when the session ends.
//! A shutdown kills the session and wakes nobody, so the being would wait for a wake-up that never comes. What
//! the shutdown stopped is written here before anything is signalled, and the next Portal tells the being from it.
//!
//! One entry a session, under its `session_id`. An entry is there for as long as the being has not been told: it
//! comes off when Heart has accepted the callback (2xx) and at no other time. That is all the de-duplication
//! there is: a session that is not in the file is never told of again, and a `session_id` is never given twice.

use crate::heart_callback::{deliver_callback, HeartCallback};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;
use tokio::sync::Mutex as AsyncMutex;
use tracing::{info, warn};

pub const REASON: &str = "门户关机 (Portal shut down while the session was running)";
pub const FILE_NAME: &str = "shutdown-sessions.json";
/// How much of the end of a session's output is kept for the being. Enough to see where it stopped.
pub const OUTPUT_MAX_BYTES: usize = 16 * 1024;
const COMMAND_MAX_CHARS: usize = 200;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoppedSession {
    pub session_id: String,
    /// The first line of the command, without the variables set in front of it (`first_line`).
    pub command: String,
    pub workdir: String,
    /// The scene whose being started the session, where the call named one.
    pub scene_id: Option<String>,
    pub started_ms: u64,
    pub stopped_ms: u64,
    pub reason: String,
    /// The end of what the session had written when Portal stopped it.
    pub output: String,
    pub output_encoding: String,
    pub total_output_bytes: u64,
    /// What a session killed by Portal exits with, as `portal_process` and the exit callback report it.
    pub exit_code: i32,
}

impl StoppedSession {
    /// The callback a session that exits makes (`heart_callback::payload_with_tail`), and in it that the session
    /// was interrupted and why.
    fn payload(&self, portal_name: &str) -> Value {
        json!({
            "source": "portal",
            "task_id": self.session_id,
            "summary": format!("portal_exec interrupted: '{}': {}", self.command, self.reason),
            "result": {
                "session_id": self.session_id,
                "status": "interrupted",
                "error": self.reason,
                "exit_code": self.exit_code,
                "output": self.output,
                "output_encoding": self.output_encoding,
                "command": self.command,
                "workdir": self.workdir,
                "elapsed_secs": self.stopped_ms.saturating_sub(self.started_ms) / 1000,
                "portal_name": portal_name,
                "truncated": (self.output.len() as u64) < self.total_output_bytes,
                "total_output_bytes": self.total_output_bytes,
            }
        })
    }
}

/// The first line of a command, at most 200 characters, without the `NAME=value` words in front of it: what is
/// kept on disk names the command and holds none of the variables it was given.
pub fn first_line(command: &str) -> String {
    let mut line = command.lines().next().unwrap_or_default().trim_start();
    while let Some(rest) = after_assignment(line) {
        line = rest.trim_start();
    }
    line.chars().take(COMMAND_MAX_CHARS).collect()
}

/// What follows a leading `NAME=value` word, as a POSIX shell reads one: the value runs to the first blank that
/// is not quoted or escaped.
fn after_assignment(line: &str) -> Option<&str> {
    let name = line.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))?;
    if name == 0 || line.as_bytes()[0].is_ascii_digit() || line.as_bytes()[name] != b'=' {
        return None;
    }
    let mut quote = None;
    let mut characters = line[name + 1..].char_indices();
    while let Some((at, c)) = characters.next() {
        match (quote, c) {
            (None, c) if c.is_whitespace() => return Some(&line[name + 1 + at..]),
            (None, '\'' | '"') => quote = Some(c),
            (Some(open), c) if c == open => quote = None,
            (None | Some('"'), '\\') => { characters.next(); }
            _ => {}
        }
    }
    Some("")
}

#[derive(Default, Serialize, Deserialize)]
struct OnDisk {
    version: u32,
    sessions: Vec<StoppedSession>,
}

pub struct ShutdownSessions {
    path: PathBuf,
    /// One reader and writer of the file at a time.
    lock: AsyncMutex<()>,
}

impl ShutdownSessions {
    pub fn new(path: PathBuf) -> Self {
        Self { path, lock: AsyncMutex::new(()) }
    }

    /// The sessions on file: the ones the being has not been told of.
    pub fn on_file(&self) -> Vec<StoppedSession> {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        match serde_json::from_str::<OnDisk>(&text) {
            Ok(file) => file.sessions,
            Err(error) => {
                warn!("could not read {}: {error}", self.path.display());
                Vec::new()
            }
        }
    }

    fn save(&self, sessions: &[StoppedSession]) -> Result<()> {
        if sessions.is_empty() {
            return match std::fs::remove_file(&self.path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error).with_context(|| format!("removing {}", self.path.display())),
                _ => Ok(()),
            };
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        let tmp = self.path.with_extension("json.tmp");
        {
            use std::io::Write;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options.open(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
            file.write_all(&serde_json::to_vec_pretty(&OnDisk { version: 1, sessions: sessions.to_vec() })?)?;
            file.sync_all()?;
        }
        std::fs::rename(&tmp, &self.path).with_context(|| format!("renaming {} into place", tmp.display()))
    }

    /// Writes down the sessions a shutdown is about to stop. Called before any of them is signalled.
    pub async fn add(&self, stopped: Vec<StoppedSession>) {
        let _one = self.lock.lock().await;
        let mut sessions = self.on_file();
        for session in stopped {
            if !sessions.iter().any(|other| other.session_id == session.session_id) {
                sessions.push(session);
            }
        }
        if let Err(error) = self.save(&sessions) {
            warn!("could not write down the sessions this shutdown stops: {error:#}");
        }
    }

    /// Tells the being of `sessions`, which were on file when this Portal started, one callback each. One Heart
    /// accepted comes off the file; one it did not stays for the next start.
    pub async fn tell(&self, sessions: Vec<StoppedSession>, callback: &HeartCallback) {
        let Some(config) = callback.config() else {
            return;
        };
        for session in sessions {
            let payload = session.payload(&config.portal_name);
            if !deliver_callback(config.clone(), session.session_id.clone(), payload).await {
                continue;
            }
            info!("told the being that session {} was stopped by a Portal shutdown", session.session_id);
            let _one = self.lock.lock().await;
            let mut left = self.on_file();
            left.retain(|other| other.session_id != session.session_id);
            if let Err(error) = self.save(&left) {
                warn!("could not take session {} off the shutdown record: {error:#}", session.session_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_line_of_a_command_is_kept_without_the_variables_in_front_of_it() {
        assert_eq!(first_line("make test"), "make test");
        assert_eq!(first_line("npm run build\nnpm test\n"), "npm run build");
        assert_eq!(first_line("TOKEN=sk-secret make deploy"), "make deploy");
        assert_eq!(first_line("  A=1 B='two words' C=\"three \\\" words\" D=a\\ b ./run.sh --flag=1"), "./run.sh --flag=1");
        assert_eq!(first_line("TOKEN=sk-secret"), "");
        // Not assignments: an argument with `=`, a word that starts with a digit, a path.
        assert_eq!(first_line("./run.sh A=1"), "./run.sh A=1");
        assert_eq!(first_line("1A=1 x"), "1A=1 x");
        assert_eq!(first_line(""), "");
        let long = first_line(&"中".repeat(500));
        assert_eq!(long.chars().count(), 200);
    }

    #[test]
    fn the_callback_has_every_key_of_an_exit_callback_and_says_interrupted_and_why() {
        let session = StoppedSession {
            session_id: "sess_abc".into(), command: "sleep 600".into(), workdir: "/ws".into(), scene_id: Some("scene-42".into()),
            started_ms: 1_000, stopped_ms: 43_500, reason: REASON.into(), output: "tail".into(), output_encoding: "utf8".into(),
            total_output_bytes: 9, exit_code: 137,
        };
        let payload = session.payload("alice-laptop");
        let exited = crate::heart_callback::build_callback_payload(&crate::heart_callback::CallbackTask {
            session_id: "sess_abc".into(), command: "sleep 600".into(), workdir: "/ws".into(), exit_code: 137, elapsed_secs: 42,
            output_encoding: crate::tools::text::OutputEncoding::Utf8,
        }, "alice-laptop", b"tail", 9);
        let keys = |value: &Value| value.as_object().unwrap().keys().cloned().collect::<std::collections::BTreeSet<_>>();
        assert_eq!(keys(&payload), keys(&exited));
        let mut expected = keys(&exited["result"]);
        expected.extend(["status".to_string(), "error".to_string()]);
        assert_eq!(keys(&payload["result"]), expected);
        // Every key the two share has the same value, but for the one line Heart shows.
        for key in keys(&exited["result"]) {
            assert_eq!(payload["result"][&key], exited["result"][&key], "{key}");
        }
        assert_eq!((&payload["source"], &payload["task_id"]), (&exited["source"], &exited["task_id"]));
        assert_eq!((&payload["result"]["status"], &payload["result"]["error"]), (&json!("interrupted"), &json!(REASON)));
        assert!(payload["summary"].as_str().unwrap().contains("门户关机"));
    }
}
