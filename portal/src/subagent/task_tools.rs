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

    /// Says on the task's row that a tool call is about to start a process, before it does: a group with no number
    /// yet. A Portal that dies between starting the process and writing its group down leaves this mark, and the
    /// next Portal then cannot say that nothing of the task is left (`reap::reap_recorded`). `started` puts the
    /// group in its place. The mark comes off with whatever it has become, by `remove` or on drop.
    #[cfg(unix)]
    pub async fn starting(&self) -> RecordedGroup {
        let group = ToolGroup { pgid: 0, started: String::new() };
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

/// A group on the task's row, or the mark of one that is about to be started. It comes off when the process has
/// ended: `remove` where that is waited for, and on drop where the tool call was abandoned and its process killed
/// with it, or never started.
#[cfg(unix)]
pub struct RecordedGroup {
    tools: TaskTools,
    group: Option<ToolGroup>,
}

#[cfg(unix)]
impl RecordedGroup {
    /// The process is there: its group takes the place of the mark, in one write. The caller holds the group's
    /// leader unreaped, and takes the group off the record before it reaps the leader: a group on record is one
    /// whose number is still its own.
    pub async fn started(&mut self, pgid: i32) {
        // A start time that cannot be read names nothing: such a group is never signalled from the record.
        let group = ToolGroup { pgid, started: super::reap::started(pgid).unwrap_or_default() };
        if let Some(mark) = self.group.replace(group.clone()) {
            self.tools.change(|groups| match groups.iter().position(|other| *other == mark) {
                Some(at) => groups[at] = group,
                None => groups.push(group),
            }).await;
        }
    }

    pub async fn remove(mut self) {
        if let Some(group) = self.group.take() {
            self.tools.change(|groups| take_off(groups, &group)).await;
        }
    }
}

/// Takes one entry off: two calls that are about to start their processes have the same mark on the row.
#[cfg(unix)]
fn take_off(groups: &mut Vec<ToolGroup>, group: &ToolGroup) {
    if let Some(at) = groups.iter().position(|other| other == group) {
        groups.remove(at);
    }
}

#[cfg(unix)]
impl Drop for RecordedGroup {
    fn drop(&mut self) {
        if let (Some(group), Ok(runtime)) = (self.group.take(), tokio::runtime::Handle::try_current()) {
            let tools = self.tools.clone();
            runtime.spawn(async move { tools.change(|groups| take_off(groups, &group)).await });
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A task that is running in a ledger of its own, and that ledger's file.
    fn task(tag: &str) -> (TaskTools, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("portal-task-tools-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("ledger.json");
        let mut ledger = Ledger::load(path.clone());
        ledger.start_task("sub_task", "scene-42", "Refactor auth", &root.display().to_string(), Some("desktop-1"));
        ledger.tasks[0].tool_groups = Some(Vec::new());
        ledger.save().unwrap();
        (TaskTools::new("sub_task", Arc::new(AsyncMutex::new(ledger))), path)
    }

    /// The groups on the task's row, as the file has them: what a Portal that restarts would read.
    fn on_file(path: &std::path::Path) -> Vec<ToolGroup> {
        Ledger::load(path.to_path_buf()).task("sub_task").unwrap().tool_groups.clone().unwrap()
    }

    fn mark() -> ToolGroup {
        ToolGroup { pgid: 0, started: String::new() }
    }

    // The process is a real one, the test's own child in a group of its own. No Portal is killed here: the file
    // is read at each step, which is what a Portal that died at that step would have left.
    #[tokio::test]
    async fn a_call_is_on_file_before_its_process_is_started_and_its_group_takes_the_marks_place() {
        use std::os::unix::process::CommandExt;
        let (tools, path) = task("starting");
        let mut recorded = tools.starting().await;
        assert_eq!(on_file(&path), vec![mark()], "on file before anything is started");
        let mut child = std::process::Command::new("/bin/sleep").arg("30").process_group(0).spawn().unwrap();
        let group = child.id() as i32;
        recorded.started(group).await;
        assert_eq!(on_file(&path), vec![ToolGroup { pgid: group, started: crate::subagent::reap::started(group).unwrap() }]);
        child.kill().unwrap();
        recorded.remove().await;
        child.wait().unwrap();
        assert_eq!(on_file(&path), vec![]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn a_call_whose_process_never_started_takes_its_own_mark_off_and_no_other() {
        let (tools, path) = task("never-started");
        let (first, second) = (tools.starting().await, tools.starting().await);
        assert_eq!(on_file(&path), vec![mark(), mark()]);
        // The first could not start its process and is dropped. The second is still about to.
        drop(first);
        for _ in 0..200 {
            if on_file(&path).len() == 1 { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(on_file(&path), vec![mark()]);
        second.remove().await;
        assert_eq!(on_file(&path), vec![]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
