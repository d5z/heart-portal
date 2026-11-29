//! Stopping the process group a task started for itself and for nothing else (D8), the way the desktop stops a lost
//! executor's (`work-reap.ts`): SIGTERM to the group, three seconds for it to go, then SIGKILL, one second more.
//!
//! What is outside the group is never signalled. A process the group started that left it (a detached child) is only
//! reported, because outside the group nothing is known to be the task's alone.

use std::collections::HashSet;
use std::time::Duration;
use tokio::time;

const TERM_GRACE: Duration = Duration::from_secs(3);
const KILL_GRACE: Duration = Duration::from_secs(1);
const POLL: Duration = Duration::from_millis(100);

struct Row {
    pid: i32,
    ppid: i32,
    pgid: i32,
}

/// Every process that is still running, as `ps` lists it. One that has exited and only waits for its parent to read
/// its status is not running. `None` when `ps` could not be asked.
async fn running() -> Option<Vec<Row>> {
    let output = tokio::process::Command::new("ps").args(["-axo", "pid=,ppid=,pgid=,stat="]).output().await.ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).lines().filter_map(|line| {
        let mut fields = line.split_whitespace();
        let (pid, ppid, pgid, stat) = (fields.next()?, fields.next()?, fields.next()?, fields.next()?);
        if stat.starts_with('Z') {
            return None;
        }
        Some(Row { pid: pid.parse().ok()?, ppid: ppid.parse().ok()?, pgid: pgid.parse().ok()? })
    }).collect())
}

/// Looks every 100 ms until nothing of the group is running or the time is up, and answers whether the group is gone.
async fn gone(pgid: i32, within: Duration) -> bool {
    let until = time::Instant::now() + within;
    loop {
        if running().await.is_some_and(|rows| !rows.iter().any(|row| row.pgid == pgid)) {
            return true;
        }
        if time::Instant::now() >= until {
            return false;
        }
        time::sleep(POLL).await;
    }
}

/// Stops the group and answers whether something the task started may still be running afterwards.
///
/// That is the case when a member outlived SIGKILL, and when a process the group started had left it before the
/// signal and is still there. A group Portal is itself a member of is not the task's alone and is left as it is.
///
/// The caller knows the group is the task's: it holds the group's leader unreaped, or it has just read that the
/// leader started when the task's did.
pub async fn reap(pgid: i32) -> bool {
    if pgid <= 1 || pgid == unsafe { libc::getpgrp() } {
        return true;
    }
    let Some(before) = running().await else { return true };
    let members: HashSet<i32> = before.iter().filter(|row| row.pgid == pgid).map(|row| row.pid).collect();
    // What the group started and no longer holds: descendants of its members that sit in another group.
    let mut started = members.clone();
    loop {
        let children: Vec<i32> = before.iter().filter(|row| started.contains(&row.ppid) && !started.contains(&row.pid)).map(|row| row.pid).collect();
        if children.is_empty() {
            break;
        }
        started.extend(children);
    }
    let left: Vec<i32> = started.difference(&members).copied().collect();
    if !members.is_empty() {
        unsafe { libc::kill(-pgid, libc::SIGTERM) };
        if !gone(pgid, TERM_GRACE).await {
            unsafe { libc::kill(-pgid, libc::SIGKILL) };
            if !gone(pgid, KILL_GRACE).await {
                return true;
            }
        }
    }
    !left.is_empty() && running().await.is_none_or(|rows| rows.iter().any(|row| left.contains(&row.pid)))
}

/// What became of a group read back from the ledger after a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    /// Its leader was the recorded process, so the group was still the task's and was stopped (`reap`). `true` when
    /// something it started may still be running.
    Stopped(bool),
    /// Its leader is gone and no process runs under its number: nothing of the group is left. No signal was sent.
    /// What its members started outside the group cannot be looked for: with the members gone nothing leads to
    /// it. The caller knows whether the group could have started anything (`stop_left_behind`).
    Gone,
    /// Nothing can be said of it, and no signal was sent: processes run under the number but its leader is not the
    /// recorded process, so the number no longer proves they are the task's; or the group was never named; or the
    /// process table could not be read.
    Unknown,
}

/// Looks at a group read back from the ledger after a restart, when nothing is held that proves the number is still
/// the task's, and stops it when it is. It is the task's only while its leader is the process that was recorded: one
/// that started at the recorded time. Without that leader no signal is sent, and the group is only looked for.
pub async fn reap_recorded(pgid: i32, recorded: &str) -> Recorded {
    // A group whose leader's start time was never read, and the mark of a tool call that had not started its
    // process yet (`TaskTools::starting`), name nothing.
    if pgid <= 1 || recorded.is_empty() {
        return Recorded::Unknown;
    }
    if started(pgid).as_deref() == Some(recorded) {
        return Recorded::Stopped(reap(pgid).await);
    }
    without_its_leader(pgid, running().await.as_deref())
}

/// What the process table says of a group whose leader is not the recorded process any more. `None`: the table
/// could not be read.
fn without_its_leader(pgid: i32, rows: Option<&[Row]>) -> Recorded {
    match rows {
        Some(rows) if !rows.iter().any(|row| row.pgid == pgid) => Recorded::Gone,
        _ => Recorded::Unknown,
    }
}

/// When the process started, in a form that is only compared for equality. A process ID is handed out again after its
/// process is gone. The start time with it names one process: two with the same ID cannot have started at the same
/// microsecond (macOS) or clock tick of the same boot (Linux). `None` when the process is not there or cannot be read.
///
/// macOS: `proc_pidinfo(PROC_PIDTBSDINFO)`, the kernel's own record, which is what `ps -o lstart` prints to the second
/// in the local time zone. It answers for processes of the same user, which pi is.
#[cfg(target_os = "macos")]
pub fn started(pid: i32) -> Option<String> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let read = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, &mut info as *mut _ as *mut libc::c_void, size) };
    (read == size).then(|| format!("{}.{:06}", info.pbi_start_tvsec, info.pbi_start_tvusec))
}

/// Linux: the start time in `/proc/<pid>/stat`, counted in clock ticks since boot, with the boot's ID.
#[cfg(target_os = "linux")]
pub fn started(pid: i32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    Some(format!("{}:{}", boot.trim(), stat_start(&stat)?))
}

/// Anywhere else nothing is read, so no group is recorded and none is signalled after a restart.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn started(_pid: i32) -> Option<String> {
    None
}

/// Field 22 of `/proc/<pid>/stat`. The command name in field 2 may hold spaces and brackets, so the fields are
/// counted from behind its last bracket.
#[cfg(any(target_os = "linux", test))]
fn stat_start(stat: &str) -> Option<&str> {
    stat.rsplit_once(')')?.1.split_whitespace().nth(19)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_time_names_one_process_and_is_absent_for_none() {
        let own = std::process::id() as i32;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            assert!(started(own).is_some());
            assert_eq!(started(own), started(own));
            let mut other = std::process::Command::new("/bin/sh").args(["-c", "exit 0"]).spawn().unwrap();
            assert_ne!(started(other.id() as i32), started(own));
            let gone = other.id() as i32;
            other.wait().unwrap();
            assert_eq!(started(gone), None);
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        assert_eq!(started(own), None);
    }

    #[test]
    fn the_linux_start_time_is_read_behind_a_command_name_with_brackets() {
        let stat = "4242 (a b) c)) S 1 4242 4242 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 987654 1000 10 18446744073709551615 0 0";
        assert_eq!(stat_start(stat), Some("987654"));
        assert_eq!(stat_start("4242 no brackets"), None);
    }

    #[tokio::test]
    async fn a_group_number_that_is_nobodys_own_is_never_signalled() {
        assert!(reap(0).await);
        assert!(reap(1).await);
        assert!(reap(-7).await);
        assert!(reap(unsafe { libc::getpgrp() }).await);
    }

    // The five ways a recorded group is found after a restart (S4d). Three are told here on real processes: the
    // leader gone and nothing under its number, the leader gone and a member left, the leader still the recorded
    // process. The fourth, a group the row does not name, is a matter of the task's row and is told in `mod.rs`
    // (`a_restart_cannot_vouch_...`), on real processes too. The fifth, a process table that cannot be read, is
    // told on a table that is handed in: the real one can be read in a test, and nothing in a test may take `ps`
    // away from the tests that run beside it.

    /// A real process that leads a group of its own, and the number and start time a ledger would hold for it.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn leader(script: &str) -> (std::process::Child, i32, String) {
        use std::os::unix::process::CommandExt;
        let child = std::process::Command::new("/bin/sh").args(["-c", script]).stdin(std::process::Stdio::null()).process_group(0).spawn().unwrap();
        let pgid = child.id() as i32;
        let started = started(pgid).unwrap();
        (child, pgid, started)
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn a_recorded_group_whose_leader_is_gone_and_that_holds_nothing_is_gone_and_gets_no_signal() {
        // Real process: a leader that has ended and been reaped. Nothing runs under its number.
        let (mut child, pgid, recorded) = leader("exit 0");
        child.wait().unwrap();
        assert_eq!(reap_recorded(pgid, &recorded).await, Recorded::Gone);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn a_recorded_group_whose_leader_is_gone_but_that_still_holds_a_process_is_unknown_and_gets_no_signal() {
        // Real processes: the leader starts a member in its own group that writes down every signal it gets, waits
        // until it is told to go, and ends. The member stays under the leader's number.
        let root = std::env::temp_dir().join(format!("portal-reap-member-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let script = format!(r#"(for signal in HUP INT QUIT TERM USR1 USR2; do trap "echo $signal >> '{0}/signals'" $signal; done; echo up > '{0}/up'; while :; do sleep 0.1; done) &
while [ ! -e '{0}/go' ]; do sleep 0.05; done"#, root.display());
        let (mut child, pgid, recorded) = leader(&script);
        for _ in 0..200 {
            if root.join("up").exists() { break; }
            time::sleep(Duration::from_millis(25)).await;
        }
        assert!(root.join("up").exists(), "the member is up");
        std::fs::write(root.join("go"), "").unwrap();
        child.wait().unwrap();
        let members = || running_in(pgid);
        assert_eq!(started(pgid), None, "the leader is gone");
        assert!(!members().is_empty(), "the member is left under its number");

        assert_eq!(reap_recorded(pgid, &recorded).await, Recorded::Unknown);
        time::sleep(Duration::from_millis(300)).await;
        assert!(!members().is_empty(), "the member is left running");
        assert!(!root.join("signals").exists(), "no signal came to it");

        for pid in members() {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn a_recorded_group_whose_leader_is_the_recorded_process_is_stopped() {
        // Real process: a leader that is still there, started when the record says.
        let (mut child, pgid, recorded) = leader("while :; do sleep 0.1; done");
        assert_eq!(reap_recorded(pgid, &recorded).await, Recorded::Stopped(false));
        assert!(child.wait().unwrap().code().is_none(), "it was ended by a signal");
        assert!(running_in(pgid).is_empty());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn a_recorded_number_another_process_leads_now_is_unknown_and_gets_no_signal() {
        // Real process, with a record that is not its own: the number is in use, by a process that started at
        // another time.
        let (mut child, pgid, recorded) = leader("while :; do sleep 0.1; done");
        assert_eq!(reap_recorded(pgid, &format!("{recorded}0")).await, Recorded::Unknown);
        time::sleep(Duration::from_millis(200)).await;
        assert_eq!(started(pgid), Some(recorded), "it is left running");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[tokio::test]
    async fn a_group_that_was_never_named_is_unknown() {
        // No process at all: the mark of a tool call that had not started its process, and a start time that could
        // not be read when the group was written down.
        assert_eq!(reap_recorded(0, "").await, Recorded::Unknown);
        assert_eq!(reap_recorded(std::process::id() as i32, "").await, Recorded::Unknown);
    }

    #[test]
    fn without_its_leader_a_group_is_gone_only_when_the_table_was_read_and_holds_none_of_it() {
        // A stand-in for the process table: rows that are handed in, and no table at all.
        let rows = [Row { pid: 11, ppid: 1, pgid: 10 }, Row { pid: 21, ppid: 1, pgid: 20 }];
        assert_eq!(without_its_leader(30, Some(&rows)), Recorded::Gone);
        assert_eq!(without_its_leader(10, Some(&rows)), Recorded::Unknown);
        assert_eq!(without_its_leader(30, Some(&[])), Recorded::Gone);
        // The table could not be read: nothing is called gone.
        assert_eq!(without_its_leader(30, None), Recorded::Unknown);
    }

    /// The processes that run under a group number, as `ps` lists them.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn running_in(pgid: i32) -> Vec<i32> {
        let output = std::process::Command::new("ps").args(["-axo", "pid=,pgid=,stat="]).output().unwrap();
        String::from_utf8_lossy(&output.stdout).lines().filter_map(|line| {
            let mut fields = line.split_whitespace();
            let (pid, group, stat) = (fields.next()?, fields.next()?, fields.next()?);
            (group == pgid.to_string() && !stat.starts_with('Z')).then(|| pid.parse().ok())?
        }).collect()
    }
}
