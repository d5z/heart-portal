//! Own only this MCP server's process tree. This is lifecycle containment,
//! not a filesystem/network sandbox or a boundary against hostile same-user code.
#[cfg(windows)]
pub(crate) use super::windows_job::Child;
use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(windows))]
pub(crate) use tokio::process::Child;
use tokio::process::Command;

#[derive(Clone, Copy)]
pub(crate) enum Launch {
    Kit,
    Runner,
    Task,
    Installer,
    Tool {
        background: bool,
        #[cfg(windows)]
        host_shell: Option<crate::exec_policy::ExecShell>,
    },
}

impl Launch {
    pub(super) fn pipe_stdin(self) -> bool {
        matches!(
            self,
            Self::Kit
                | Self::Runner
                | Self::Tool {
                    background: true,
                    ..
                }
        )
    }

    #[cfg(unix)]
    fn configure_io(self, command: &mut Command) {
        use std::process::Stdio;
        command
            .stdin(if self.pipe_stdin() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(if matches!(self, Self::Installer) {
                Stdio::null()
            } else {
                Stdio::piped()
            })
            .stderr(Stdio::piped())
            .kill_on_drop(true);
    }
}

pub(crate) struct ProcessOwner {
    stopped: AtomicBool,
    #[cfg(windows)]
    job: Option<super::windows_job::KitJob>,
    #[cfg(windows)]
    sandbox_pid: Option<u32>,
    #[cfg(unix)]
    group: i32,
    #[cfg(unix)]
    command_pid: i32,
}

impl ProcessOwner {
    #[cfg(unix)]
    fn exit_observed(pid: i32) -> std::io::Result<bool> {
        loop {
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if result == 0 {
                return Ok(unsafe { info.si_pid() } != 0);
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    #[cfg(unix)]
    pub async fn wait_unreaped(&self) -> std::io::Result<()> {
        while !Self::exit_observed(self.command_pid)? {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Ok(())
    }

    pub(crate) fn spawn_tool(
        command: &mut Command,
        background: bool,
        _config: &crate::config::PortalConfig,
        _shell: crate::exec_policy::ExecShell,
    ) -> Result<(Child, Self)> {
        let launch = Launch::Tool {
            background,
            #[cfg(windows)]
            host_shell: (_config.security.permission_mode
                == crate::config::PermissionMode::FullAccess)
                .then_some(_shell),
        };
        #[cfg(not(unix))]
        return Self::spawn(command, launch);

        #[cfg(unix)]
        {
            use std::process::Stdio;

            // Drop cannot run if Portal is killed. Start a private group before
            // launching the tool. Its leader waits on a pipe held only by Portal
            // and on EOF signals its own group, never a PID from saved state.
            let mut guard = Command::new("/bin/sh");
            guard
                .env_clear()
                .current_dir("/")
                .args(["-c", "trap '' TERM HUP INT; read -r unused; kill -KILL 0"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let (mut leader, mut owner) = Self::spawn_group(&mut guard)?;
            launch.configure_io(command);
            let child = command.process_group(owner.group).spawn()?;
            owner.command_pid = child.id().expect("newly spawned tool") as i32;
            // Child::wait closes stdin unless we take it first. Reap the leader
            // even when a completed background session is retained for log reads.
            let lifetime = leader.stdin.take();
            tokio::spawn(async move {
                let _ = leader.wait().await;
                drop(lifetime);
            });
            Ok((child, owner))
        }
    }

    pub(crate) fn spawn(command: &mut Command, launch: Launch) -> Result<(Child, Self)> {
        #[cfg(windows)]
        {
            let (child, job) = super::windows_job::KitJob::spawn(command, launch)?;
            let sandbox_pid = match launch {
                Launch::Tool {
                    host_shell: None, ..
                } => child.id(),
                _ => None,
            };
            Ok((
                child,
                Self {
                    stopped: AtomicBool::new(false),
                    job: Some(job),
                    sandbox_pid,
                },
            ))
        }
        #[cfg(unix)]
        {
            launch.configure_io(command);
            Self::spawn_group(command)
        }
        #[cfg(not(any(windows, unix)))]
        anyhow::bail!("MCP process ownership is unsupported on this platform")
    }

    #[cfg(unix)]
    fn spawn_group(command: &mut Command) -> Result<(Child, Self)> {
        // A dedicated group keeps ordinary launcher descendants together.
        command.process_group(0);
        let child = command.spawn()?;
        let group = child
            .id()
            .ok_or_else(|| anyhow::anyhow!("MCP process has no PID"))? as i32;
        Ok((
            child,
            Self {
                stopped: AtomicBool::new(false),
                group,
                command_pid: group,
            },
        ))
    }

    // Waiting on the immediate child proves nothing about its descendants.
    pub async fn confirmed_stopped(&self) -> bool {
        for _ in 0..20 {
            #[cfg(windows)]
            if self.job.as_ref().is_some_and(|job| job.empty()) { return true; }
            #[cfg(unix)]
            if unsafe { libc::kill(-self.group, 0) } == -1 &&
                std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) { return true; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        false
    }

    pub fn terminate(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        #[cfg(windows)]
        if let Some(job) = &self.job { job.terminate(); }
        #[cfg(unix)]
        {
            // McpConnection never waits/reaps before this one-shot cleanup.
            // The unreaped child pins its PID (and therefore its group number).
            // If ownership has already been lost, never signal a reusable ID.
            if Self::exit_observed(self.group).is_ok() {
                unsafe {
                    libc::kill(-self.group, libc::SIGKILL);
                }
            }
        }
    }

    /// Signal the whole owned range without closing ownership yet.
    ///
    /// The process manager uses this for the first, graceful termination
    /// phase. The range remains owned so a later `terminate()` can escalate
    /// to SIGKILL without falling back to a reused PID.
    #[cfg(unix)]
    pub fn signal(&self, signal: libc::c_int) {
        if self.stopped.load(Ordering::Acquire) || Self::exit_observed(self.group).is_err() {
            return;
        }
        unsafe {
            libc::kill(-self.group, signal);
        }
    }

}

impl Drop for ProcessOwner {
    fn drop(&mut self) {
        #[cfg(windows)]
        if !self.stopped.load(Ordering::Acquire) {
            if let (Some(pid), Ok(runtime)) = (self.sandbox_pid, tokio::runtime::Handle::try_current()) {
                if let Some(job) = self.job.take() {
                    // Keep job ownership until the cancelled tool's wrapper
                    // has revoked temporary ACLs and exited.
                    runtime.spawn(async move {
                        crate::windows_sandbox::cancel(pid).await;
                        job.terminate();
                    });
                    return;
                }
            }
        }
        self.terminate();
    }
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn missing_job_cannot_confirm_descendant_exit() {
    let owner = ProcessOwner { stopped: AtomicBool::new(true), job: None, sandbox_pid: None };
    assert!(!owner.confirmed_stopped().await);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn graceful_exit_keeps_the_leader_unreaped_until_group_cleanup() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 0"]);
        let (mut child, owner) = ProcessOwner::spawn(&mut command, Launch::Kit).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), owner.wait_unreaped())
            .await
            .unwrap()
            .unwrap();
        assert!(ProcessOwner::exit_observed(owner.group).unwrap());
        owner.terminate();
        assert!(child.wait().await.unwrap().success());
        assert_eq!(
            ProcessOwner::exit_observed(owner.group)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ECHILD)
        );
        owner.terminate(); // Repeated cleanup cannot signal the now-reusable ID.
    }

    #[tokio::test]
    async fn lost_child_ownership_prevents_group_signalling() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 0"]);
        let (mut child, owner) = ProcessOwner::spawn(&mut command, Launch::Kit).unwrap();
        child.wait().await.unwrap();
        assert_eq!(
            ProcessOwner::exit_observed(owner.group)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ECHILD)
        );
        owner.terminate();
    }
}
