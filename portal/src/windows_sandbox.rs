//! Per-invocation AppContainer: no network capabilities, explicit workspace ACL,
//! restricted inherited handles, and a kill-on-close job for the entire tree.
//! Does not change integrity labels or grant access to Everyone/All App Packages.
use anyhow::{Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{ffi::c_void, os::windows::{ffi::OsStrExt, io::{AsRawHandle, FromRawHandle, OwnedHandle}}, path::{Path, PathBuf}, ptr::{null, null_mut}};
use windows_sys::Win32::{Foundation::*, Security::{*, Authorization::*, Isolation::*},
    Storage::FileSystem::*, System::{Console::*, JobObjects::*, SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE, SECURITY_DESCRIPTOR_REVISION}, Threading::*}};

struct AclLock(OwnedHandle);
impl AclLock {
    fn acquire(cancel: HANDLE, root: &Path) -> Result<Self> {
        // Preparation is serialized per canonical workspace. A global mutex
        // would make unrelated Being workspaces wait behind one another even
        // though their standing grants and AppContainer SIDs are independent.
        let identity = root.to_string_lossy().to_ascii_lowercase();
        let digest = format!("{:x}", Sha256::digest(identity.as_bytes()));
        let name = wide(format!("Local\\Town.Portal.SandboxACL.{}", &digest[..32]));
        let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
        anyhow::ensure!(!handle.is_null(), "Cannot create sandbox ACL lock");
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        let handles = [cancel, handle.as_raw_handle()];
        let result = unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, 60000) };
        anyhow::ensure!(result != WAIT_OBJECT_0, "Sandbox cancelled before execution");
        anyhow::ensure!(result == WAIT_OBJECT_0 + 1 || result == WAIT_ABANDONED + 1, "Sandbox is busy; retry after the active command completes");
        Ok(Self(handle))
    }
}
impl Drop for AclLock { fn drop(&mut self) { unsafe { ReleaseMutex(self.0.as_raw_handle()); } } }

/// Cancel through a host-only event, never through the command's stdin.
/// The wrapper stays alive to revoke ACLs after stopping its inner job.
pub async fn cancel(pid: u32) -> bool {
    let process = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
    if process.is_null() { return false; }
    let process = unsafe { OwnedHandle::from_raw_handle(process) };
    let name = wide(format!("Local\\Town.Portal.SandboxCancel.{pid}"));
    // A zero-second timeout may beat the resumed wrapper to event creation.
    let ready = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        if unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } == WAIT_OBJECT_0 { return true; }
        let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
        if !event.is_null() {
            let event = unsafe { OwnedHandle::from_raw_handle(event) };
            if unsafe { SetEvent(event.as_raw_handle()) } == 0 { return false; }
            break;
        }
        if tokio::time::Instant::now() >= ready { return false; }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let cleanup = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } == WAIT_OBJECT_0 { return true; }
        if tokio::time::Instant::now() >= cleanup { return false; }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

// OS facts used by installers and native build tools. The helper and its
// isolated child both start with an empty environment. Never forward host
// PATH, profile, application data or credentials to the child.
pub(crate) const SYSTEM_ENV: &[&str] = &[
    "PROCESSOR_ARCHITECTURE", "PROCESSOR_ARCHITEW6432", "SystemDrive",
    "ProgramFiles", "ProgramFiles(x86)", "ProgramW6432",
    "CommonProgramFiles", "CommonProgramFiles(x86)", "CommonProgramW6432",
];

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request { pub root: PathBuf, pub cwd: PathBuf, pub source: String, pub powershell: bool,
    #[serde(default)] pub protected_paths: Vec<PathBuf> }
fn wide(value: impl AsRef<std::ffi::OsStr>) -> Vec<u16> { value.as_ref().encode_wide().chain(Some(0)).collect() }
fn check(ok: i32, label: &str) -> Result<()> {
    if ok == 0 { return Err(std::io::Error::last_os_error()).context(label.to_owned()); } Ok(())
}

struct Profile { sid: *mut c_void, acls: Vec<SavedAcl>, modified: bool, standing: bool, launched: Option<PathBuf> }
struct Capability(*mut c_void);
impl Capability {
    fn named(name: &str) -> Result<Self> {
        let mut groups = null_mut(); let mut group_count = 0;
        let mut capabilities = null_mut(); let mut count = 0;
        check(unsafe { DeriveCapabilitySidsFromName(wide(name).as_ptr(), &mut groups, &mut group_count, &mut capabilities, &mut count) }, "Derive runtime capability")?;
        unsafe {
            for index in 0..group_count { LocalFree(*groups.add(index as usize)); }
            LocalFree(groups.cast());
        }
        let result = if count == 1 { Some(unsafe { *capabilities }) } else { None };
        if result.is_none() { unsafe { for index in 0..count { LocalFree(*capabilities.add(index as usize)); } } }
        unsafe { LocalFree(capabilities.cast()); }
        Ok(Self(result.context("Unexpected registry capability result")?))
    }
}
impl Drop for Capability { fn drop(&mut self) { unsafe { LocalFree(self.0); } } }
impl Profile {
    fn create(root: &Path) -> Result<Self> {
        // A stable profile name gives one capability SID per canonical
        // workspace. The SID is retained by the standing ACL cache, while the
        // process token is still created afresh for every command.
        let identity = root.to_string_lossy().to_ascii_lowercase();
        let digest = format!("{:x}", Sha256::digest(identity.as_bytes()));
        let name = wide(format!("Town.Portal.Workspace.{}", &digest[..32]));
        let mut sid = null_mut();
        let hr = unsafe { CreateAppContainerProfile(name.as_ptr(), name.as_ptr(), name.as_ptr(), null(), 0, &mut sid) };
        if hr < 0 {
            // CreateAppContainerProfile reports an existing stable profile as
            // an error. Resolve its SID instead of creating a new profile or
            // retrying the command with a host token.
            let derive = unsafe { DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut sid) };
            anyhow::ensure!(derive >= 0 && !sid.is_null(), "CreateAppContainerProfile failed: {hr:#x}");
        }
        anyhow::ensure!(!sid.is_null(), "CreateAppContainerProfile returned no SID");
        Ok(Self { sid, acls: vec![], modified: false, standing: false, launched: None })
    }
    fn prepare_entry(&mut self, mut acl: SavedAcl, directory: bool, access: u32) -> Result<()> {
        // A shared file's DACL belongs to every alias. Do not touch it, even
        // through parent inheritance. Never run with a pre-existing grant on it.
        if acl.shared {
            anyhow::ensure!(!acl_has_grant(acl.dacl, self.sid, 0), "Shared file already has sandbox access");
            return Ok(());
        }
        let root = self.acls[0].handle.as_ref().unwrap().as_raw_handle();
        drop(acl.reopen(root).context("Sandbox requires file-ID based ACL restoration")?);
        if access == 0 { acl.restrict(self.sid, true)?; }
        else { acl.grant(self.sid, access, directory)?; }
        // Keep the rollback descriptor and NTFS ID, not one open handle per file.
        acl.handle = None;
        self.acls.push(acl);
        Ok(())
    }
}
impl Drop for Profile {
    fn drop(&mut self) {
        let root = self.acls.first().and_then(|acl| acl.handle.as_ref()).map(|h| h.as_raw_handle());
        if self.modified && !self.standing {
            // Restore by ID only. Parent ACL propagation could change unrelated
            // hard links or follow directory links added while the command ran.
            for acl in &self.acls {
                if let Err(error) = acl.restore(root) { eprintln!("Sandbox ACL cleanup failed: {error:#}"); }
            }
            if let Some(path) = &self.launched {
                if let Err(error) = remove_inherited(path, self.sid) { eprintln!("Sandbox ACL cleanup failed: {error:#}"); }
            }
        }
        // The profile is deliberately retained with its workspace capability
        // SID. Deleting it would make the standing ACL grant unusable and
        // force a full tree rewrite on the next command.
        unsafe { FreeSid(self.sid); }
    }
}

struct SavedAcl { handle: Option<OwnedHandle>, id: i64, descriptor: *mut c_void, dacl: *mut ACL, protected: bool, auto_inherited: bool, reparse: bool, shared: bool }
impl SavedAcl {
    fn open(path: &Path) -> Result<Self> {
        // Never follow reparse points while changing security descriptors.
        let handle = unsafe { CreateFileW(wide(path).as_ptr(), READ_CONTROL | WRITE_DAC,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, null(), OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT, null_mut()) };
        anyhow::ensure!(handle != INVALID_HANDLE_VALUE, "Cannot open sandbox ACL: {}", std::io::Error::last_os_error());
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut descriptor = null_mut(); let mut dacl = null_mut();
        let code = unsafe { GetSecurityInfo(handle.as_raw_handle(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION,
            null_mut(), null_mut(), &mut dacl, null_mut(), &mut descriptor) };
        anyhow::ensure!(code == 0, "Read sandbox ACL failed: {code}");
        let mut saved = Self { handle: Some(handle), id: 0, descriptor, dacl, protected: false, auto_inherited: false, reparse: false, shared: false };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        check(unsafe { GetFileInformationByHandle(saved.handle.as_ref().unwrap().as_raw_handle(), &mut info) }, "Read sandbox file identity")?;
        saved.id = (((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64) as i64;
        saved.reparse = info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0;
        saved.shared = info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 && info.nNumberOfLinks > 1;
        anyhow::ensure!(!dacl.is_null(), "Refusing workspace with a NULL DACL");
        let mut control = 0; let mut revision = 0;
        check(unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) }, "Read ACL inheritance")?;
        saved.protected = control & SE_DACL_PROTECTED != 0;
        saved.auto_inherited = control & SE_DACL_AUTO_INHERITED != 0;
        Ok(saved)
    }
    fn apply(&self, dacl: *mut ACL, protected: bool) -> Result<()> {
        // SetSecurityInfo recursively rewrites descendants, including hard links
        // to files outside the project. Set only this open object. Inheritable
        // ACEs still apply when the command creates new children.
        let mut sd = SECURITY_DESCRIPTOR::default();
        let descriptor = (&mut sd as *mut SECURITY_DESCRIPTOR).cast();
        check(unsafe { InitializeSecurityDescriptor(descriptor, SECURITY_DESCRIPTOR_REVISION) }, "Initialize sandbox ACL")?;
        check(unsafe { SetSecurityDescriptorDacl(descriptor, 1, dacl, 0) }, "Build sandbox descriptor")?;
        check(unsafe { SetSecurityDescriptorControl(descriptor, SE_DACL_PROTECTED, if protected { SE_DACL_PROTECTED } else { 0 }) }, "Protect sandbox descriptor")?;
        check(unsafe { SetKernelObjectSecurity(self.handle.as_ref().unwrap().as_raw_handle(), DACL_SECURITY_INFORMATION, descriptor) }, "Apply sandbox ACL")
    }
    fn grant(&self, sid: *mut c_void, access: u32, inherit: bool) -> Result<()> {
        // Stable workspace SIDs make preparation idempotent after a deleted
        // marker or an interrupted first run; do not accumulate duplicate ACEs.
        if acl_has_grant(self.dacl, sid, access) { return Ok(()); }
        let entry = EXPLICIT_ACCESS_W { grfAccessPermissions: access, grfAccessMode: GRANT_ACCESS,
            grfInheritance: 0,
            Trustee: TRUSTEE_W { pMultipleTrustee: null_mut(), MultipleTrusteeOperation: 0,
                TrusteeForm: TRUSTEE_IS_SID, TrusteeType: TRUSTEE_IS_UNKNOWN, ptstrName: sid.cast() } };
        let mut entries = vec![entry];
        if inherit {
            // An immovable parent must still let newly created children rename
            // themselves. Existing protected children have inheritance blocked.
            entries.push(EXPLICIT_ACCESS_W {
                grfAccessPermissions: if access & FILE_WRITE_DATA != 0 { 0x001301bf } else { access },
                grfInheritance: SUB_CONTAINERS_AND_OBJECTS_INHERIT | INHERIT_ONLY,
                ..entry
            });
        }
        let mut new = null_mut();
        let code = unsafe { SetEntriesInAclW(entries.len() as u32, entries.as_ptr(), self.dacl, &mut new) };
        anyhow::ensure!(code == 0, "Build sandbox ACL failed: {code}");
        let result = self.apply(new, true);
        unsafe { LocalFree(new.cast()); }
        result
    }
    fn restrict(&self, sid: *mut c_void, deny_access: bool) -> Result<()> {
        // A stable workspace SID may already have arrived through an
        // inheritable grant before this path was created. Build a filtered ACL
        // so inherited allow entries for that SID cannot survive alongside the
        // boundary deny.
        let source_size = unsafe { (*self.dacl).AclSize as usize };
        let mut storage = vec![0u8; source_size + 256];
        let acl = storage.as_mut_ptr().cast::<ACL>();
        check(unsafe { InitializeAcl(acl, storage.len() as u32, ACL_REVISION) }, "Initialize boundary ACL")?;
        for index in 0..unsafe { (*self.dacl).AceCount } {
            let mut ace: *mut c_void = null_mut();
            check(unsafe { GetAce(self.dacl, index as u32, &mut ace) }, "Read boundary ACL entry")?;
            let header = unsafe { &*(ace.cast::<ACE_HEADER>()) };
            let same_sid = match header.AceType as u32 {
                ACCESS_ALLOWED_ACE_TYPE => unsafe { EqualSid((&(*(ace.cast::<ACCESS_ALLOWED_ACE>())).SidStart as *const u32).cast_mut().cast(), sid) != 0 },
                ACCESS_DENIED_ACE_TYPE => unsafe { EqualSid((&(*(ace.cast::<ACCESS_DENIED_ACE>())).SidStart as *const u32).cast_mut().cast(), sid) != 0 },
                _ => false,
            };
            if !same_sid { check(unsafe { AddAce(acl, ACL_REVISION, u32::MAX, ace, header.AceSize as u32) }, "Copy boundary ACL entry")?; }
        }
        if !deny_access { return self.apply(acl, self.protected); }
        let deny = EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_ALL_ACCESS,
            grfAccessMode: DENY_ACCESS,
            grfInheritance: OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
            Trustee: TRUSTEE_W { pMultipleTrustee: null_mut(), MultipleTrusteeOperation: 0,
                TrusteeForm: TRUSTEE_IS_SID, TrusteeType: TRUSTEE_IS_UNKNOWN, ptstrName: sid.cast() },
        };
        let mut denied = null_mut();
        let code = unsafe { SetEntriesInAclW(1, &deny, acl, &mut denied) };
        anyhow::ensure!(code == 0, "Add sandbox boundary deny failed: {code}");
        let result = self.apply(denied, true);
        unsafe { LocalFree(denied.cast()); }
        result
    }
    fn apply_kernel(&self, handle: HANDLE, protected: bool) -> Result<()> {
        let size = unsafe { GetSecurityDescriptorLength(self.descriptor) } as usize;
        let mut copy = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
        unsafe { std::ptr::copy_nonoverlapping(self.descriptor.cast::<u8>(), copy.as_mut_ptr().cast::<u8>(), size); }
        let descriptor = copy.as_mut_ptr().cast();
        // The low-level setter consumes AUTO_INHERIT_REQ to preserve the stored
        // AUTO_INHERITED bit; copying AUTO_INHERITED alone clears it on NTFS.
        let inheritance = if self.auto_inherited { SE_DACL_AUTO_INHERIT_REQ | SE_DACL_AUTO_INHERITED } else { 0 };
        check(unsafe { SetSecurityDescriptorControl(descriptor, SE_DACL_PROTECTED | SE_DACL_AUTO_INHERIT_REQ | SE_DACL_AUTO_INHERITED,
            inheritance | if protected { SE_DACL_PROTECTED } else { 0 }) }, "Set restored ACL inheritance")?;
        check(unsafe { SetKernelObjectSecurity(handle, DACL_SECURITY_INFORMATION, descriptor) }, "Restore original sandbox ACL")
    }
    fn restore(&self, root: Option<HANDLE>) -> Result<()> {
        let restore = |handle| self.apply_kernel(handle, self.protected);
        if let Some(handle) = &self.handle { return restore(handle.as_raw_handle()); }
        let handle = match self.reopen(root.context("Missing sandbox root handle")?) {
            Ok(handle) => handle,
            Err(error) => {
                // NTFS returns INVALID_PARAMETER for a deleted file ID. Reopen
                // support was verified for every ID before changing any ACL.
                if matches!(error.raw_os_error(), Some(code) if code == ERROR_FILE_NOT_FOUND as i32 || code == ERROR_INVALID_PARAMETER as i32) { return Ok(()); }
                return Err(error).context("Reopen sandbox object for ACL restoration");
            }
        };
        restore(handle.as_raw_handle())
    }
    fn reopen(&self, root: HANDLE) -> std::io::Result<OwnedHandle> {
        let id = FILE_ID_DESCRIPTOR { dwSize: std::mem::size_of::<FILE_ID_DESCRIPTOR>() as u32,
            Type: FileIdType, Anonymous: FILE_ID_DESCRIPTOR_0 { FileId: self.id } };
        let handle = unsafe { OpenFileById(root, &id, READ_CONTROL | WRITE_DAC,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, null(), FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT) };
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}
impl Drop for SavedAcl { fn drop(&mut self) { unsafe { LocalFree(self.descriptor); } } }

// Newly created objects have no rollback record. Remove just the package
// ACEs, never rewrite shared files or descend through a reparse point.
fn remove_inherited(root: &Path, sid: *mut c_void) -> Result<()> {
    let mut pending = vec![root.to_owned()];
    while let Some(folder) = pending.pop() {
        for entry in std::fs::read_dir(folder)? {
            let entry = entry?;
            let path = entry.path();
            let acl = SavedAcl::open(&path)?;
            if !acl.shared && acl_has_grant(acl.dacl, sid, 0) { acl.restrict(sid, false)?; }
            if !acl.reparse && entry.file_type()?.is_dir() { pending.push(path); }
        }
    }
    Ok(())
}

const WORKSPACE_GRANT: u32 = 0x001201bf;
const WRITABLE: u32 = WORKSPACE_GRANT | DELETE;
const RUNTIME_GRANT: u32 = 0x001200a9;

// Visit directories bottom-up, keeping handles only for the ancestors of
// the current entry. Do not allow moving a directory containing a boundary.
fn prepare_workspace(profile: &mut Profile, root: &Path, protected: &[PathBuf], cancel: HANDLE) -> Result<()> {
    struct Folder {
        entries: std::fs::ReadDir,
        acl: Option<SavedAcl>,
        children: u32,
        boundary: bool,
    }
    profile.acls.push(SavedAcl::open(root)?);
    profile.modified = true;
    let mut stack = vec![Folder {
        entries: std::fs::read_dir(root)?, acl: None, children: WRITABLE, boundary: true,
    }];
    while let Some(parent) = stack.last_mut() {
        anyhow::ensure!(unsafe { WaitForSingleObject(cancel, 0) } != WAIT_OBJECT_0, "Sandbox cancelled before execution");
        let Some(entry) = parent.entries.next() else {
            let folder = stack.pop().unwrap();
            if let Some(acl) = folder.acl {
                let access = if folder.boundary { folder.children & !DELETE } else { folder.children };
                profile.prepare_entry(acl, true, access)?;
                if folder.boundary { stack.last_mut().unwrap().boundary = true; }
            }
            continue;
        };
        let entry = entry?;
        let path = entry.path();
        let acl = SavedAcl::open(&path).context("Inspect workspace entry")?;
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        let access = if acl.shared || acl.reparse || parent.children == 0 || protected.contains(&path)
            || crate::sensitive_paths::is_secret_name(&name) { 0 }
            else if matches!(name.as_str(), ".git" | ".codex" | ".agents" | "portal.toml" | "desktop-portal.toml" | "mcp.toml") { RUNTIME_GRANT }
            else { parent.children };
        let boundary = access != WRITABLE;
        if boundary { parent.boundary = true; }
        if !acl.reparse && entry.file_type()?.is_dir() {
            stack.push(Folder { entries: std::fs::read_dir(path)?, acl: Some(acl), children: access, boundary });
        } else {
            profile.prepare_entry(acl, false, access)?;
        }
    }
    profile.acls[0].grant(profile.sid, WORKSPACE_GRANT, true)
}

fn acl_has_grant(dacl: *mut ACL, sid: *mut c_void, required: u32) -> bool {
    if dacl.is_null() { return false; }
    let count = unsafe { (*dacl).AceCount };
    for index in 0..count {
        let mut ace: *mut c_void = null_mut();
        if unsafe { GetAce(dacl, index as u32, &mut ace) } == 0 || ace.is_null() { continue; }
        let header = unsafe { &*(ace.cast::<ACE_HEADER>()) };
        if header.AceType as u32 != ACCESS_ALLOWED_ACE_TYPE { continue; }
        let allowed = unsafe { &*(ace.cast::<ACCESS_ALLOWED_ACE>()) };
        let ace_sid = (&allowed.SidStart as *const u32).cast_mut().cast();
        if unsafe { EqualSid(ace_sid, sid) } != 0 && allowed.Mask & required == required { return true; }
    }
    false
}

fn cache_marker(root: &Path) -> PathBuf { root.join(".portal-runtime").join(".portal-acl-cache") }

fn cache_matches(root: &Path, runtime: Option<&Path>, sid: *mut c_void) -> Result<bool> {
    let marker = cache_marker(root);
    let expected = runtime.map(|path| path.to_string_lossy().into_owned()).unwrap_or_default();
    let actual = match std::fs::read_to_string(&marker) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("Read sandbox ACL cache marker"),
    };
    if actual.trim() != expected { return Ok(false); }
    let workspace = SavedAcl::open(root)?;
    if !acl_has_grant(workspace.dacl, sid, WORKSPACE_GRANT) { return Ok(false); }
    if let Some(runtime) = runtime {
        let runtime_acl = SavedAcl::open(runtime)?;
        if !acl_has_grant(runtime_acl.dacl, sid, RUNTIME_GRANT) { return Ok(false); }
    }
    Ok(true)
}

fn boundary_paths(root: &Path, protected_paths: &[PathBuf], sid: *mut c_void) -> Result<Vec<PathBuf>> {
    let mut result = Vec::new();
    // Standing grants make ordinary invocations cheap. Look for newly
    // created sensitive paths, but prune generated trees that can contain
    // hundreds of thousands of files. A path already restricted by the full
    // preparation pass has no package grant and therefore does not invalidate
    // the standing cache again.
    let mut directories = vec![root.to_owned()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            let sensitive = crate::sensitive_paths::is_secret_name(&name) || protected_paths.contains(&path);
            use std::os::windows::fs::MetadataExt;
            let metadata = entry.metadata()?;
            let reparse = metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
            if sensitive || reparse {
                let acl = SavedAcl::open(&path)?;
                if acl_has_grant(acl.dacl, sid, 0) { result.push(path.clone()); }
            }
            if metadata.is_dir() && !reparse {
                directories.push(path);
            }
        }
    }
    Ok(result)
}

struct Attributes { storage: Vec<usize>, pointer: LPPROC_THREAD_ATTRIBUTE_LIST }
impl Attributes {
    fn new() -> Result<Self> {
        let mut size = 0;
        unsafe { InitializeProcThreadAttributeList(null_mut(), 3, 0, &mut size); }
        anyhow::ensure!(size > 0 && size < 65536, "Invalid process attribute allocation");
        let mut storage = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
        let pointer = storage.as_mut_ptr().cast();
        check(unsafe { InitializeProcThreadAttributeList(pointer, 3, 0, &mut size) }, "Initialize process attributes")?;
        Ok(Self { storage, pointer })
    }
    fn set<T>(&mut self, kind: u32, value: &mut T) -> Result<()> {
        check(unsafe { UpdateProcThreadAttribute(self.pointer, 0, kind as usize,
            (value as *mut T).cast(), std::mem::size_of::<T>(), null_mut(), null()) }, "Set sandbox process attribute")
    }
}
impl Drop for Attributes { fn drop(&mut self) { unsafe { DeleteProcThreadAttributeList(self.pointer); } let _ = &self.storage; } }

pub fn run_payload(encoded: &str) -> Result<u32> {
    anyhow::ensure!(encoded.len() < 28000, "Invalid sandbox payload size");
    let request: Request = serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(encoded)?)?;
    run(&request)
}

pub fn run(request: &Request) -> Result<u32> {
    // Default host DACL, non-inherited handle, no AppContainer grant.
    let event = unsafe { CreateEventW(null(), 1, 0, wide(format!("Local\\Town.Portal.SandboxCancel.{}", std::process::id())).as_ptr()) };
    anyhow::ensure!(!event.is_null(), "Cannot create sandbox cancellation event");
    let cancel = unsafe { OwnedHandle::from_raw_handle(event) };
    let root = request.root.canonicalize()?;
    let cwd = request.cwd.canonicalize()?;
    anyhow::ensure!(root.is_dir() && cwd.is_dir() && cwd.starts_with(&root) && root.parent().is_some(), "Invalid sandbox workspace");
    anyhow::ensure!(!request.source.contains('\0'), "Command contains NUL");
    let cwd_text = cwd.to_string_lossy();
    let cwd_native = cwd_text.strip_prefix(r"\\?\").unwrap_or(&cwd_text);
    anyhow::ensure!(!cwd_native.starts_with("UNC\\"), "Network workspaces are not supported by the offline sandbox");
    let mut profile = Profile::create(&root)?;
    let mut config = crate::config::PortalConfig::default();
    config.security.workspace_root = root.clone();
    config.security.permission_mode = crate::config::PermissionMode::Supervised;
    config.config_path = request.protected_paths.first().cloned();
    let task_environment = crate::task_environment::prepare(&config, &cwd)?;
    // Resolve once and fail closed if an explicitly protected configuration is
    // missing. Silently dropping it would turn its old location into writable data.
    let protected_paths = request.protected_paths.iter().map(|p| p.canonicalize()
        .context("Resolve protected sandbox configuration")).collect::<Result<Vec<_>>>()?;
    let runtime_root = task_environment.runtime.as_ref().map(|runtime| runtime.root.as_path());
    let mut cache_ready = cache_matches(&root, runtime_root, profile.sid)?;
    // Name-based secret/config exclusions need a fresh boundary pass. Keep the
    // fast standing-grant path for ordinary projects; once a boundary object
    // exists, use the original full preparation so every descendant is checked.
    if cache_ready && !boundary_paths(&root, &protected_paths, profile.sid)?.is_empty() { cache_ready = false; }
    // Only the first preparation (or an invalidated cache) needs the global
    // ACL mutex. Commands using an already materialized grant do not wait for
    // another command to finish.
    let acl_lock = if cache_ready { None } else { Some(AclLock::acquire(cancel.as_raw_handle(), &root)?) };
    if acl_lock.is_some() {
        cache_ready = cache_matches(&root, runtime_root, profile.sid)?;
        // Another invocation may have materialized the standing grant while
        // this call waited. Recheck boundaries after the lock handoff too;
        // otherwise a newly-created secret path could bypass the deny pass.
        if cache_ready && !boundary_paths(&root, &protected_paths, profile.sid)?.is_empty() { cache_ready = false; }
    }
    if !cache_ready {
        prepare_workspace(&mut profile, &root, &protected_paths, cancel.as_raw_handle())?;
        if let Some(runtime) = &task_environment.runtime {
            anyhow::ensure!(!runtime.root.starts_with(&root), "Bundled runtime must be outside the writable workspace");
            // As in the workspace, snapshot and apply children before their parent.
            // The runtime may live on another volume, so retain its own handles.
            for entry in walkdir::WalkDir::new(&runtime.root).follow_links(false).contents_first(true) {
                if unsafe { WaitForSingleObject(cancel.as_raw_handle(), 0) } == WAIT_OBJECT_0 { return Ok(137); }
                let entry = entry.context("Inspect bundled runtime")?;
                let acl = SavedAcl::open(entry.path())?;
                anyhow::ensure!(!acl.reparse, "Bundled runtime must contain ordinary files");
                acl.grant(profile.sid, RUNTIME_GRANT, entry.file_type().is_dir())?;
                profile.acls.push(acl);
            }
        }
    }
    let system = PathBuf::from(std::env::var_os("SystemRoot").context("SystemRoot unavailable")?);
    let exe = if request.powershell { system.join(r"System32\WindowsPowerShell\v1.0\powershell.exe") } else { system.join(r"System32\cmd.exe") };
    let source = if request.powershell {
        // Match the approved root and actual process cwd. Mounting cwd itself
        // at the drive root makes PowerShell clamp ".." to the subdirectory.
        let drive = crate::config::workspace_path_from_canonical(root.clone());
        let literal = |path: &Path| -> Result<String> {
            Ok(path.to_str().context("Invalid PowerShell path")?.replace('\'', "''"))
        };
        let script = format!("try {{ Import-Module Microsoft.PowerShell.Management,Microsoft.PowerShell.Utility -ErrorAction Stop; New-PSDrive -Name Workspace -PSProvider FileSystem -Root '{}' -ErrorAction Stop | Out-Null; Set-Location -LiteralPath 'Workspace:\\{}' -ErrorAction Stop }} catch {{ [Console]::Error.WriteLine($_.ToString()); exit 126 }};\n{}", literal(&drive)?, literal(cwd.strip_prefix(&root)?)?, request.source);
        // Windows PowerShell forces CLIXML on redirected stderr for
        // -EncodedCommand even with -OutputFormat Text. Transport the same
        // UTF-16 payload as data and dot-source it to preserve explicit exits.
        format!("\"{}\" -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command \". ([ScriptBlock]::Create([Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('{}'))))\"", exe.display(),
            crate::exec_policy::powershell_encoded_command(&script))
    } else { format!("\"{}\" /D /S /C \"{}\"", exe.display(), request.source) };
    let mut command = wide(source);
    let runtime_capabilities = [Capability::named("registryRead")?, Capability::named("lpacInstrumentation")?, Capability::named("lpacCom")?];
    let mut entries: Vec<_> = runtime_capabilities.iter().map(|capability| SID_AND_ATTRIBUTES { Sid: capability.0, Attributes: 0x4 /* SE_GROUP_ENABLED */ }).collect();
    let mut capabilities = SECURITY_CAPABILITIES { AppContainerSid: profile.sid, Capabilities: entries.as_mut_ptr(), CapabilityCount: entries.len() as u32, Reserved: 0 };
    let mut attributes = Attributes::new()?;
    attributes.set(PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, &mut capabilities)?;
    let mut lpac = 1u32; // PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT
    attributes.set(PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY, &mut lpac)?;
    let current = unsafe { GetCurrentProcess() };
    let mut owned = vec![];
    for kind in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        let original = unsafe { GetStdHandle(kind) };
        let mut copied = null_mut();
        check(unsafe { DuplicateHandle(current, original, current, &mut copied, 0, 1, DUPLICATE_SAME_ACCESS) }, "Duplicate sandbox stdio")?;
        owned.push(unsafe { OwnedHandle::from_raw_handle(copied) });
    }
    let mut handles = [owned[0].as_raw_handle(), owned[1].as_raw_handle(), owned[2].as_raw_handle()];
    attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &mut handles)?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = handles[0]; startup.StartupInfo.hStdOutput = handles[1]; startup.StartupInfo.hStdError = handles[2];
    startup.lpAttributeList = attributes.pointer;
    // No credentials, client capability paths, proxy configuration or host PATH.
    let mut environment = std::collections::BTreeMap::new();
    for (key, value) in task_environment.variables { environment.insert(key.to_uppercase(), value); }
    for &key in SYSTEM_ENV {
        if let Ok(value) = std::env::var(key) {
            environment.insert(key.to_ascii_uppercase(), value);
        }
    }
    environment.insert("SYSTEMROOT".into(), system.display().to_string());
    environment.insert("WINDIR".into(), system.display().to_string());
    environment.insert("COMSPEC".into(), system.join(r"System32\cmd.exe").display().to_string());
    // The isolated environment has no host module search path. Resolve the
    // built-in Windows PowerShell cmdlets from the shell we actually launch.
    environment.insert("PSMODULEPATH".into(), system.join(r"System32\WindowsPowerShell\v1.0\Modules").display().to_string());
    let mut env = vec![];
    for (key, value) in environment {
        env.extend(wide(format!("{key}={value}")));
    }
    env.push(0);
    let job_handle = unsafe { CreateJobObjectW(null(), null()) };
    anyhow::ensure!(!job_handle.is_null(), "Cannot create sandbox job");
    let job = unsafe { OwnedHandle::from_raw_handle(job_handle) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
    limits.BasicLimitInformation.ActiveProcessLimit = 32;
    check(unsafe { SetInformationJobObject(job.as_raw_handle(), JobObjectExtendedLimitInformation,
        (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(), std::mem::size_of_val(&limits) as u32) }, "Configure sandbox job")?;
    let mut info = PROCESS_INFORMATION::default();
    check(unsafe { CreateProcessW(wide(&exe).as_ptr(), command.as_mut_ptr(), null(), null(), 1,
        CREATE_NO_WINDOW | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
        env.as_ptr().cast(), wide(cwd_native).as_ptr(), &startup.StartupInfo, &mut info) }, "Create AppContainer process")?;
    let process = unsafe { OwnedHandle::from_raw_handle(info.hProcess) };
    let thread = unsafe { OwnedHandle::from_raw_handle(info.hThread) };
    let initialized = (|| -> Result<()> {
        check(unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) }, "Assign sandbox job")?;
        let mut token = null_mut();
        check(unsafe { OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY, &mut token) }, "Inspect sandbox token")?;
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let mut is_container = 0u32; let mut size = 0;
        check(unsafe { GetTokenInformation(token.as_raw_handle(), TokenIsAppContainer,
            (&mut is_container as *mut u32).cast(), 4, &mut size) }, "Verify AppContainer token")?;
        anyhow::ensure!(is_container == 1, "Process is not an AppContainer");
        if !cache_ready {
            if let Some(runtime) = runtime_root {
                std::fs::write(cache_marker(&root), runtime.to_string_lossy().as_bytes())
                    .context("Write sandbox ACL cache marker")?;
            }
        }
        anyhow::ensure!(unsafe { ResumeThread(thread.as_raw_handle()) } == 1, "Cannot resume sandbox process");
        profile.launched = Some(root.clone());
        profile.standing = runtime_root.is_some();
        Ok(())
    })();
    if let Err(error) = initialized { unsafe { TerminateProcess(process.as_raw_handle(), 126); } return Err(error); }
    if profile.standing { drop(acl_lock); }
    let handles = [cancel.as_raw_handle(), process.as_raw_handle()];
    let completed = unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, INFINITE) };
    if completed == WAIT_OBJECT_0 {
        check(unsafe { TerminateJobObject(job.as_raw_handle(), 137) }, "Cancel sandbox job")?;
        anyhow::ensure!(unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) } == WAIT_OBJECT_0, "Wait for cancelled sandbox failed");
        // A cancelled first preparation must not leave standing grants behind.
        // Let Profile restore the captured descriptors; the next invocation
        // will notice the missing root grant and prepare again.
        profile.standing = false;
    } else { anyhow::ensure!(completed == WAIT_OBJECT_0 + 1, "Wait for sandbox failed"); }
    let mut code = 126;
    check(unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) }, "Read sandbox exit code")?;
    unsafe { TerminateJobObject(job.as_raw_handle(), code); }
    drop(job); // Stop descendants before ACL revocation.
    Ok(code)
}
