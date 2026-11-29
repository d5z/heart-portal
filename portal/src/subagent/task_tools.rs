//! What a task's executor starts through the tool bridge goes on the task's ledger row for as long as it runs, so
//! a Portal that restarts under the task can stop it with the task (D8).
//!
//! Only a tool call that names a task is written down. A call Heart makes itself names none: what it starts, a
//! service the being left running included, is never on record and is never stopped from here.

use std::sync::Arc;
use tokio::sync::Mutex as AsyncMutex;

use super::ledger::{Ledger, ToolGroup};

/// The task a tool call is made for. The tool bridge of a task gives its tool host one; no other tool host has one.
/// Where process groups are not read (Windows) it is carried and nothing is written down.
#[derive(Clone)]
#[cfg_attr(not(unix), allow(dead_code))]
pub struct TaskTools {
    task_id: String,
    ledger: Arc<AsyncMutex<Ledger>>,
}

impl TaskTools {
    pub fn new(task_id: &str, ledger: Arc<AsyncMutex<Ledger>>) -> Self {
        Self { task_id: task_id.to_string(), ledger }
    }

    /// Changes the groups on the task's row and writes the ledger, under the lock and with the write every other
    /// change of the row has.
    #[cfg(unix)]
    async fn change(&self, change: impl FnOnce(&mut Vec<ToolGroup>)) {
        let mut ledger = self.ledger.lock().await;
        if let Some(record) = ledger.tasks.iter_mut().find(|record| record.task_id == self.task_id) {
            change(record.tool_groups.get_or_insert_default());
            ledger.save_lossy();
        }
    }

    /// Writes down the group a tool call has just started. The caller holds the group's leader unreaped, and takes
    /// the group off the record before it reaps the leader: a group on record is one whose number is still its own.
    #[cfg(unix)]
    pub async fn record(&self, pgid: i32) -> RecordedGroup {
        // A start time that cannot be read names nothing: such a group is never signalled from the record.
        let group = ToolGroup { pgid, started: super::reap::started(pgid).unwrap_or_default() };
        self.change(|groups| groups.push(group.clone())).await;
        RecordedGroup { tools: self.clone(), group: Some(group) }
    }

    /// Stops what the task's tool calls started and is still running, the way a lost run's group is stopped, and
    /// answers whether something of it may still be running. `None` when nothing of theirs was running.
    ///
    /// A group whose leader is no longer the recorded process has been killed already: this Portal kills a group
    /// it started before it reaps the leader.
    #[cfg(unix)]
    pub async fn stop_all(&self) -> Option<bool> {
        let groups = self.ledger.lock().await.task(&self.task_id).and_then(|record| record.tool_groups.clone()).unwrap_or_default();
        if groups.is_empty() {
            return None;
        }
        let remain = futures_util::future::join_all(groups.iter().map(|group| async move {
            group.started.is_empty() || (super::reap::started(group.pgid).as_deref() == Some(group.started.as_str()) && super::reap::reap(group.pgid).await)
        })).await;
        Some(remain.contains(&true))
    }
}

/// A group on the task's row. It comes off when the process has ended: `remove` where that is waited for, and on
/// drop where the tool call was abandoned and its process killed with it.
#[cfg(unix)]
pub struct RecordedGroup {
    tools: TaskTools,
    group: Option<ToolGroup>,
}

#[cfg(unix)]
impl RecordedGroup {
    pub async fn remove(mut self) {
        if let Some(group) = self.group.take() {
            self.tools.change(|groups| groups.retain(|other| *other != group)).await;
        }
    }
}

#[cfg(unix)]
impl Drop for RecordedGroup {
    fn drop(&mut self) {
        if let (Some(group), Ok(runtime)) = (self.group.take(), tokio::runtime::Handle::try_current()) {
            let tools = self.tools.clone();
            runtime.spawn(async move { tools.change(|groups| groups.retain(|other| *other != group)).await });
        }
    }
}
