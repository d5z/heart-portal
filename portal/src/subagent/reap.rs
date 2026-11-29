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

/// Stops a group read back from the ledger after a restart, when nothing is held that proves the number is still the
/// task's. It is the task's only while its leader is the process that was recorded: one that started at the recorded
/// time. A leader that is gone or started at another time gets no signal, and what the task left is unknown.
pub async fn reap_recorded(pgid: i32, recorded: &str) -> bool {
    if started(pgid).as_deref() != Some(recorded) {
        return true;
    }
    reap(pgid).await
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
}
