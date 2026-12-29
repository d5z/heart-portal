//! Stable Rust/Tokio cannot pass a job list to Command::spawn. Keep the
//! command's explicit argv, cwd and environment and adapt only the OS launch.
use super::Launch;
use crate::{exec_policy::ExecShell, windows_process};
use anyhow::{Context, Result};
use std::{
    ffi::OsStr,
    fs::File,
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, OwnedHandle},
        process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};
use windows_sys::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{JobObjects::*, Threading::*},
};

pub(super) struct KitJob(OwnedHandle);

impl KitJob {
    pub(super) fn spawn(
        command: &mut tokio::process::Command,
        launch: Launch,
    ) -> Result<(Child, Self)> {
        let kit = matches!(launch, Launch::Kit);
        if kit {
            command.env("HEART_PORTAL_KIT_JOB", "1");
        }
        let command = command.as_std();
        let (application, line) = command_line(command, launch)?;
        let env = environment(command, launch)?;
        let job = Self(windows_process::job(kit)?);

        let (input, stdin) = if launch.pipe_stdin() {
            let (read, write) = io::pipe()?;
            (
                OwnedHandle::from(read),
                Some(ChildStdin::from_std(OwnedHandle::from(write).into())?),
            )
        } else {
            (File::open("NUL")?.into(), None)
        };
        let (output, stdout) = if matches!(launch, Launch::Installer) {
            (File::options().write(true).open("NUL")?.into(), None)
        } else {
            let (read, write) = io::pipe()?;
            (
                OwnedHandle::from(write),
                Some(ChildStdout::from_std(OwnedHandle::from(read).into())?),
            )
        };
        let (read, error) = io::pipe()?;
        let stderr = Some(ChildStderr::from_std(OwnedHandle::from(read).into())?);
        // cmd rejects verbatim drive paths and silently runs in the Windows directory.
        let cwd = command
            .get_current_dir()
            .map(|dir| crate::config::workspace_path_from_canonical(dir.to_owned()));
        let process = windows_process::create(
            &application,
            line,
            cwd.as_deref(),
            &env,
            [input, output, error.into()],
            &job.0,
            None,
        )?;
        Ok((
            Child {
                process: process.handle,
                pid: process.id,
                stdin,
                stdout,
                stderr,
            },
            job,
        ))
    }

    pub(super) fn empty(&self) -> bool {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        let ok = unsafe {
            QueryInformationJobObject(
                self.0.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                size_of_val(&info) as u32,
                std::ptr::null_mut(),
            )
        };
        ok != 0 && info.ActiveProcesses == 0
    }

    pub(super) fn terminate(&self) {
        if unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) } == 0 {
            tracing::warn!(error=%io::Error::last_os_error(), "Job termination failed");
        }
    }
}

// ProcessOwner owns tree cancellation, including cooperative sandbox cleanup.
// Waiting only holds a process handle, never a job handle or a reusable PID.
pub(crate) struct Child {
    process: OwnedHandle,
    pid: u32,
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
}

impl Child {
    pub fn id(&self) -> Option<u32> {
        Some(self.pid)
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let mut code = 0;
        unsafe {
            match WaitForSingleObject(self.process.as_raw_handle(), 0) {
                WAIT_TIMEOUT => Ok(None),
                WAIT_OBJECT_0
                    if GetExitCodeProcess(self.process.as_raw_handle(), &mut code) != 0 =>
                {
                    Ok(Some(ExitStatus::from_raw(code)))
                }
                _ => Err(io::Error::last_os_error()),
            }
        }
    }

    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        drop(self.stdin.take());
        if let Some(status) = self.try_wait()? {
            return Ok(status);
        }
        let process = self.process.try_clone()?;
        tokio::task::spawn_blocking(move || {
            let mut code = 0;
            unsafe {
                if WaitForSingleObject(process.as_raw_handle(), INFINITE) != WAIT_OBJECT_0
                    || GetExitCodeProcess(process.as_raw_handle(), &mut code) == 0
                {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(ExitStatus::from_raw(code))
        })
        .await?
    }

    pub fn start_kill(&mut self) -> io::Result<()> {
        if unsafe { TerminateProcess(self.process.as_raw_handle(), 1) } == 0 {
            let error = io::Error::last_os_error();
            if self.try_wait()?.is_none() {
                return Err(error);
            }
        }
        Ok(())
    }

    pub async fn kill(&mut self) -> io::Result<()> {
        self.start_kill()?;
        self.wait().await.map(|_| ())
    }
}

// The caller explicitly supplies any inherited variables. Command handles
// case-insensitive keys and removals before we serialize its Windows block.
fn environment(command: &Command, launch: Launch) -> Result<Vec<u16>> {
    let mut block = Vec::new();
    for (name, value) in command.get_envs() {
        let Some(value) = value else { continue };
        // Windows keeps per-drive working directories in hidden entries such
        // as "=X:=...". Only pass through unchanged entries from the parent
        // on launches that inherit its environment. Kit and sandbox inputs
        // must never be able to supply a hidden key.
        let key = name.as_encoded_bytes();
        if key.contains(&b'=') {
            anyhow::ensure!(
                key.starts_with(b"=")
                    && matches!(
                        launch,
                        Launch::Installer
                            | Launch::Tool {
                                host_shell: Some(_),
                                ..
                            }
                    )
                    && std::env::vars_os().any(|(k, v)| k == name && v == value),
                "Invalid environment key"
            );
        }
        anyhow::ensure!(!key.is_empty(), "Invalid environment key");
        let start = block.len();
        block.extend(name.encode_wide());
        block.push(b'=' as u16);
        block.extend(value.encode_wide());
        anyhow::ensure!(!block[start..].contains(&0), "NUL in environment");
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

fn executable(command: &Command) -> Result<PathBuf> {
    let path = Path::new(command.get_program());
    anyhow::ensure!(!path.as_os_str().is_empty(), "Empty executable");
    if path.components().count() > 1 {
        let fallback = windows_process::exe_fallback(path, windows_process::DEFAULT_PATHEXT);
        return Ok(std::path::absolute(fallback.as_deref().unwrap_or(path))?);
    }
    let name = if path.extension().is_none() {
        path.with_extension("exe")
    } else {
        path.to_owned()
    };
    // Match Command's search order. Never search the task cwd implicitly.
    let override_path = command
        .get_envs()
        .find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
        .and_then(|(_, value)| value);
    let mut dirs = Vec::new();
    if let Some(value) = override_path {
        dirs.extend(std::env::split_paths(value));
    }
    dirs.push(
        std::env::current_exe()?
            .parent()
            .context("No application directory")?
            .to_owned(),
    );
    if let Some(windows) = std::env::var_os("SystemRoot") {
        dirs.push(Path::new(&windows).join("System32"));
        dirs.push(windows.into());
    }
    if let Some(value) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&value));
    }
    let resolved = dirs
        .into_iter()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(&name))
        .find(|file| file.is_file())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Executable not found"))?;
    Ok(std::path::absolute(resolved)?)
}

fn command_line(command: &Command, launch: Launch) -> Result<(PathBuf, Vec<u16>)> {
    let exe = crate::config::workspace_path_from_canonical(executable(command)?);
    let batch = exe
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"));
    let raw = matches!(
        launch,
        Launch::Tool {
            host_shell: Some(ExecShell::Default),
            ..
        }
    );
    let mut line = Vec::new();
    if batch {
        anyhow::ensure!(
            !exe.as_os_str()
                .as_encoded_bytes()
                .iter()
                .any(|c| matches!(c, b'\r' | b'\n' | b'"')),
            "Invalid batch script path"
        );
        line.extend("cmd.exe /d /e:on /v:off /c \"".encode_utf16());
    }
    // The script path is also parsed by cmd. Keep carets inside quotes
    // and protect literal percent signs just like those in arguments.
    line.push(b'"' as u16);
    for unit in exe.as_os_str().encode_wide() {
        append_literal(&mut line, unit, batch);
    }
    line.push(b'"' as u16);
    for arg in command.get_args() {
        line.push(b' ' as u16);
        if raw {
            // configure_shell_command already supplied the raw /S /C quoting.
            line.extend(arg.encode_wide());
        } else {
            append_argument(&mut line, arg, batch)?;
        }
    }
    if batch {
        line.push(b'"' as u16);
        let system = std::env::var_os("SystemRoot").context("Missing SystemRoot")?;
        return Ok((PathBuf::from(system).join(r"System32\cmd.exe"), line));
    }
    Ok((exe, line))
}

fn append_literal(line: &mut Vec<u16>, unit: u16, batch: bool) {
    if batch && unit == b'%' as u16 {
        line.extend("%%cd:~,".encode_utf16());
    }
    line.push(unit);
}

// Native argv follows the CRT backslash rules. Batch shims have a second
// parser: quote metacharacters and prevent percent expansion, as in Rust's
// std/sys/args/windows.rs. Never apply cmd syntax to native executables.
fn append_argument(line: &mut Vec<u16>, arg: &OsStr, batch: bool) -> Result<()> {
    let bytes = arg.as_encoded_bytes();
    if batch {
        anyhow::ensure!(
            !bytes.iter().any(|c| matches!(c, b'\r' | b'\n')),
            "Line break in batch argument"
        );
    }
    let quoted = arg.is_empty()
        || if batch {
            bytes.ends_with(b"\\")
                || bytes
                    .iter()
                    .any(|c| !(c.is_ascii_alphanumeric() || br"#$*+-./:?@\_".contains(c)))
        } else {
            bytes.iter().any(|c| matches!(c, b' ' | b'\t'))
        };
    const SLASH: u16 = b'\\' as u16;
    const QUOTE: u16 = b'"' as u16;
    if quoted {
        line.push(QUOTE);
    }
    let mut slashes = 0;
    for unit in arg.encode_wide() {
        if unit == QUOTE {
            line.extend(std::iter::repeat_n(SLASH, slashes));
            line.push(if batch { QUOTE } else { SLASH });
        }
        append_literal(line, unit, batch);
        slashes = if unit == SLASH { slashes + 1 } else { 0 };
    }
    if quoted {
        line.extend(std::iter::repeat_n(SLASH, slashes));
        line.push(QUOTE);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    #[tokio::test]
    async fn explicit_dotted_program_can_omit_exe() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let _fixture_dir = crate::kits::tests::TestKits(dir.clone());
        let exe = dir.join("runner.1.exe");
        std::fs::copy(std::env::var_os("COMSPEC").unwrap(), &exe).unwrap();
        for program in [dir.join("runner.1"), exe] {
            let mut cmd = tokio::process::Command::new(program);
            cmd.env("SystemRoot", std::env::var_os("SystemRoot").unwrap())
                .args(["/d", "/c", "exit 17"]);
            let (mut child, _job) = KitJob::spawn(&mut cmd, Launch::Task).unwrap();
            assert_eq!(child.wait().await.unwrap().code(), Some(17));
        }
    }

    #[tokio::test]
    async fn drive_directories_are_only_passed_through_from_the_parent() {
        const MARKER: &str = "HEART_PORTAL_ENV_TEST_EXE";
        if std::env::var_os(MARKER).is_none() {
            // cd creates a real hidden drive entry even if the test runner
            // itself wasn't started from cmd. Never mutate its environment.
            use std::os::windows::process::CommandExt;
            let result = Command::new(std::env::var_os("COMSPEC").unwrap())
                .env(MARKER, std::env::current_exe().unwrap())
                .args(["/D", "/C"])
                .raw_arg(format!(r#"cd /d . && "%{MARKER}%" drive_directories_are_only_passed_through_from_the_parent"#))
                .output().unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stdout)
            );
            assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
            return;
        }
        let (key, value) = std::env::vars_os()
            .find(|(k, _)| matches!(k.as_encoded_bytes(), [b'=', _, b':']))
            .expect("cmd drive directory");
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.env_clear().env(&key, &value);
        let mut entry = key.clone();
        entry.push("=");
        entry.push(&value);
        let expected = entry.encode_wide().chain([0, 0]).collect::<Vec<_>>();
        assert_eq!(environment(&command, Launch::Installer).unwrap(), expected);
        assert!(environment(&command, Launch::Kit).is_err());
        command.env(&key, "changed");
        assert!(environment(&command, Launch::Installer).is_err());
        command.env_clear().env("a=b", "invalid");
        assert!(environment(&command, Launch::Installer).is_err());

        for background in [false, true] {
            let mut cmd = tokio::process::Command::new(std::env::var_os("COMSPEC").unwrap());
            crate::exec_policy::configure_shell_command(
                &mut cmd,
                &format!("if defined {MARKER} exit /b 1"),
                &crate::config::PortalConfig::default(),
                ".",
                ExecShell::Default,
            );
            let (mut child, _owner) = KitJob::spawn(
                &mut cmd,
                Launch::Tool {
                    background,
                    host_shell: Some(ExecShell::Default),
                },
            )
            .unwrap();
            assert!(child.wait().await.unwrap().success());
        }
    }

    #[test]
    fn invalid_job_cannot_fall_back_to_an_unowned_process() {
        let mut command = Command::new(std::env::var_os("COMSPEC").unwrap());
        command.args(["/D", "/C", "exit"]).env_clear();
        command.env("SystemRoot", std::env::var_os("SystemRoot").unwrap());
        let (exe, line) = command_line(&command, Launch::Task).unwrap();
        let input = File::open("NUL").unwrap();
        let output = File::options().write(true).open("NUL").unwrap();
        let error = output.try_clone().unwrap();
        // A real, open handle of the wrong type exercises the Windows launch
        // failure without invalidating any handle the process owns.
        let not_a_job = OwnedHandle::from(input.try_clone().unwrap());
        let result = windows_process::create(
            &exe,
            line,
            None,
            &environment(&command, Launch::Task).unwrap(),
            [input.into(), output.into(), error.into()],
            &not_a_job,
            None,
        );
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn closing_the_job_stops_the_waiting_runner_without_closing_stdin() {
        let mut cmd = tokio::process::Command::new(std::env::var_os("COMSPEC").unwrap());
        cmd.args(["/D", "/Q"]).env_clear();
        for key in ["SystemRoot", "COMSPEC"] {
            cmd.env(key, std::env::var_os(key).unwrap());
        }
        let (mut child, job) = KitJob::spawn(&mut cmd, Launch::Runner).unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).split(b'\n');
        let mut member = 0;
        assert_ne!(
            unsafe {
                IsProcessInJob(
                    child.process.as_raw_handle(),
                    job.0.as_raw_handle(),
                    &mut member,
                )
            },
            0
        );
        assert_eq!(member, 1);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            use tokio::io::AsyncWriteExt;
            stdin.write_all(b"echo running\r\n").await.unwrap();
            stdin.flush().await.unwrap();
            while !lines
                .next_segment()
                .await
                .unwrap()
                .unwrap()
                .ends_with(b"running\r")
            {}
            assert!(child.try_wait().unwrap().is_none());
            drop(job);
            child.wait().await.unwrap();
            drop(stdin);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn native_arguments_reach_the_child_unchanged() {
        let args = ["", "目录 a", r#"a b\"#, r#"one\"two"#, "a&b", "100%"];
        let marker = "PORTAL_TEST_JOB_ARGUMENTS";
        if std::env::var_os(marker).is_some() {
            assert!(std::env::args()
                .collect::<Vec<_>>()
                .ends_with(&args.map(String::from)));
            println!("{marker}");
            return;
        }
        let mut cmd = tokio::process::Command::new(std::env::current_exe().unwrap());
        cmd.env_clear()
            .env(marker, "1")
            .env("SystemRoot", std::env::var_os("SystemRoot").unwrap())
            .args([
                "--exact",
                "--nocapture",
                "mcp::windows_job::tests::native_arguments_reach_the_child_unchanged",
            ])
            .args(args);
        let (mut child, _job) = KitJob::spawn(&mut cmd, Launch::Task).unwrap();
        let mut output = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut output)
            .await
            .unwrap();
        assert!(child.wait().await.unwrap().success());
        assert!(output.contains(marker));
    }
}
