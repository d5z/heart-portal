//! Native Windows launch shared by owned processes and the AppContainer wrapper.
//! A private job must already own the process when CreateProcessW returns.
//! Setting CREATE_SUSPENDED and assigning afterwards still leaks a suspended
//! process if Portal dies inside CreateProcessW or before the assignment.
use anyhow::{Context, Result};
use std::{
    ffi::OsStr,
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT},
    Security::SECURITY_CAPABILITIES,
    System::{
        JobObjects::*, Threading::*,
        WindowsProgramming::PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT,
    },
};

pub const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

// Preserve an explicit program or script. A version suffix, on the other
// hand, can be part of an executable name with the final .exe omitted.
pub fn exe_fallback(path: &Path, pathext: &str) -> Option<PathBuf> {
    let mut extensions = pathext.split(';');
    if !extensions
        .clone()
        .any(|ext| ext.eq_ignore_ascii_case(".exe"))
        || path.extension().is_some_and(|suffix| {
            extensions.any(|ext| suffix.eq_ignore_ascii_case(ext.trim_start_matches('.')))
                || path.is_file()
        })
    {
        return None;
    }
    let mut candidate = path.to_owned();
    candidate.add_extension("exe");
    candidate.is_file().then_some(candidate)
}

pub fn job(limited: bool) -> Result<OwnedHandle> {
    // A child holding the job open would defeat kill-on-close.
    let handle = unsafe { CreateJobObjectW(null(), null()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error()).context("Create process job");
    }
    let job = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if limited {
        limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        limits.BasicLimitInformation.ActiveProcessLimit = 32;
    }
    check(unsafe {
        SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of_val(&limits) as u32,
        )
    })
    .context("Configure process job")?;
    Ok(job)
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

struct Attributes {
    _storage: Vec<usize>,
    pointer: LPPROC_THREAD_ATTRIBUTE_LIST,
}

impl Attributes {
    fn new(count: u32) -> Result<Self> {
        let mut size = 0;
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut size) };
        anyhow::ensure!(size > 0, "Cannot size process attributes");
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        let pointer = storage.as_mut_ptr().cast();
        check(unsafe { InitializeProcThreadAttributeList(pointer, count, 0, &mut size) })?;
        Ok(Self {
            _storage: storage,
            pointer,
        })
    }

    // The caller keeps each value live through CreateProcessW and deletion of the list.
    unsafe fn set<T>(&mut self, kind: u32, value: &T) -> Result<()> {
        check(unsafe {
            UpdateProcThreadAttribute(
                self.pointer,
                0,
                kind as usize,
                (value as *const T).cast(),
                size_of::<T>(),
                null_mut(),
                null(),
            )
        })
        .with_context(|| format!("Set process attribute {kind}"))
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.pointer) };
    }
}

pub struct Process {
    pub handle: OwnedHandle,
    pub thread: OwnedHandle,
    pub id: u32,
}

pub fn create(
    application: &Path,
    mut command: Vec<u16>,
    directory: Option<&Path>,
    environment: &[u16],
    stdio: [OwnedHandle; 3],
    job: &OwnedHandle,
    sandbox: Option<&SECURITY_CAPABILITIES>,
) -> Result<Process> {
    fn terminated(value: &OsStr) -> Result<Vec<u16>> {
        let mut wide: Vec<_> = value.encode_wide().collect();
        anyhow::ensure!(!wide.contains(&0), "NUL in process path");
        wide.push(0);
        Ok(wide)
    }
    let application = terminated(application.as_os_str())?;
    let cwd = directory
        .map(|path| terminated(path.as_os_str()))
        .transpose()?;
    anyhow::ensure!(!command.contains(&0), "NUL in command line");
    command.push(0);
    anyhow::ensure!(
        environment.ends_with(&[0, 0]),
        "Invalid process environment"
    );

    let handles: [HANDLE; 3] = stdio.each_ref().map(AsRawHandle::as_raw_handle);
    let jobs = [job.as_raw_handle()];
    let lpac = PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT;
    let mut attrs = Attributes::new(if sandbox.is_some() { 4 } else { 2 })?;
    let mut flags = CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT;
    // Attributes borrow these arrays. The job handle is deliberately absent
    // from the inheritance list. Never retry with weaker startup attributes.
    unsafe {
        attrs.set(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;
        attrs.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &handles)?;
        if let Some(capabilities) = sandbox {
            attrs.set(PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, capabilities)?;
            attrs.set(PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY, &lpac)?;
            flags |= CREATE_SUSPENDED; // Verify the token before allowing user code.
        }
    }
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    [
        startup.StartupInfo.hStdInput,
        startup.StartupInfo.hStdOutput,
        startup.StartupInfo.hStdError,
    ] = handles;
    startup.lpAttributeList = attrs.pointer;
    for handle in handles {
        check(unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) })?;
    }
    let mut info = PROCESS_INFORMATION::default();
    check(unsafe {
        CreateProcessW(
            application.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            1,
            flags,
            environment.as_ptr().cast(),
            cwd.as_ref().map_or(null(), |path| path.as_ptr()),
            &startup.StartupInfo,
            &mut info,
        )
    })
    .context("Create process in job")?;
    Ok(Process {
        handle: unsafe { OwnedHandle::from_raw_handle(info.hProcess) },
        thread: unsafe { OwnedHandle::from_raw_handle(info.hThread) },
        id: info.dwProcessId,
    })
}
