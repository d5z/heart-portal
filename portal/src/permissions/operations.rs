//! One decision per verified operation. A delegated task shares the in-memory
//! scope; saved choices also require the original Being and conversation.
use super::{chat::Binding, Store};
use anyhow::{ensure, Result};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, future::Future, sync::Arc};
use tokio::sync::Mutex;

#[derive(Debug, Clone, Default)]
pub(crate) struct TaskDecisions(Arc<Mutex<HashMap<[u8; 32], Bounds>>>);

#[derive(Debug, Default)]
struct Bounds {
    allowed: u64,
    denied: bool,
}

pub(crate) struct Operation<'a> {
    store: &'a Store,
    chat: Option<&'a Binding>,
    decisions: &'a TaskDecisions,
    key: [u8; 32],
    saved: [u8; 32],
    version: i64,
    tool: String,
    pub(crate) label: String,
    origin: Option<String>,
    limit: u64,
    site_version: Option<i64>,
}

impl<'a> Operation<'a> {
    pub fn new(
        store: &'a Store,
        chat: Option<&'a Binding>,
        decisions: &'a TaskDecisions,
        scene: &str,
        workspace: &std::path::Path,
        resource: (&str, impl serde::Serialize, &serde_json::Value),
        read_limit: Option<u64>,
    ) -> Result<Self> {
        ensure!(!scene.is_empty(), "Missing operation conversation");
        // File and command mode changes do not grant or revoke an external
        // operation. Its own permit or web policy is part of the scope.
        let tool = resource.0.to_owned();
        let origin = if tool == "portal_web_fetch" {
            Some(url::Url::parse(resource.2.as_str().unwrap_or_default())?.origin().ascii_serialization())
        } else { None };
        let site_version = origin.as_deref().map(|site| store.devices().map(|policy| policy.site_version(site))).transpose()?;
        // The caller supplies a normalized tool contract and exact input or a
        // bounded read. Never persist argument text, URLs or response content.
        let scope = Sha256::digest(serde_json::to_vec(&(
            store.subject(), workspace, super::identity(workspace)?, resource, site_version,
        ))?);
        let saved: [u8; 32] = Sha256::digest([scope.as_slice(), scene.as_bytes()].concat()).into();
        let (version, _) = store.operation_state(&saved)?;
        let key = Sha256::digest([scope.as_slice(), &version.to_le_bytes()].concat()).into();
        // This display label is shown before saving. It contains no inputs,
        // URL paths or internal permission identifiers and never grants access.
        let mut label = workspace.file_name().unwrap_or_default().to_string_lossy()
            .chars().filter(|c| !c.is_control()).take(32).collect::<String>();
        if !label.is_empty() { label.push_str(" · "); }
        label.push_str(&uuid::Uuid::new_v4().simple().to_string()[..6]);
        Ok(Self {
            store, chat, decisions, key, saved, version, tool, label, origin, limit: read_limit.unwrap_or(1), site_version,
        })
    }

    pub fn check(&self) -> Result<()> {
        self.checked_limit().map(|_| ())
    }

    fn checked_limit(&self) -> Result<u64> {
        let (version, limit) = self.store.operation_state(&self.saved)?;
        ensure!(self.version == version, "Operation permission revoked");
        if let Some(origin) = &self.origin {
            ensure!(self.site_version == Some(self.store.devices()?.site_version(origin)), "Website permissions changed");
        }
        ensure!(
            self.chat.is_none_or(|chat| self.store.chats.current(chat)),
            "Task or permissions changed. Review the operation again."
        );
        Ok(limit)
    }

    // Serialize the decision, never execution. A stored choice cannot attest
    // to the source of an unbound RPC. In that case show the operation once.
    pub async fn review(&self, confirm_source: bool, prompt: impl Future<Output = Result<String>>) -> Result<String> {
        let mut decisions = self.decisions.0.lock().await;
        let saved_limit = self.checked_limit()?;
        let bounds = decisions.entry(self.key).or_default();
        if !confirm_source && (self.limit <= bounds.allowed || self.limit <= saved_limit) {
            return Ok("allow-once".into());
        }
        if bounds.denied {
            return Ok("deny".into());
        }
        let answer = prompt.await?;
        self.check()?;
        // A name is only accepted as part of an explicit permanent decision.
        let named = if answer.starts_with('{') {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct NamedChoice { always: String }
            let choice: NamedChoice = serde_json::from_str(&answer)?;
            ensure!(!choice.always.trim().is_empty() && choice.always.chars().count() <= 80
                && !choice.always.chars().any(char::is_control), "Invalid operation label");
            Some(choice.always)
        } else { None };
        let decision = if named.is_some() { "allow-always" } else { answer.as_str() };
        match decision {
            "allow-task" | "allow-always" => {
                if decision == "allow-always" {
                    self.store.save_operation(&self.saved, self.version, self.limit, &self.tool,
                        self.origin.as_deref(), named.as_deref().unwrap_or(&self.label))?;
                }
                bounds.allowed = bounds.allowed.max(self.limit);
                Ok("allow-once".into())
            }
            "deny" => {
                bounds.denied = true;
                Ok(answer)
            }
            _ => Ok(answer),
        }
    }
}
