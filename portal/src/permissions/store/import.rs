//! Native user selection grants one copy, never a reusable file grant.
use super::{file_identity, identity, Store};
use crate::{
    config::{PermissionMode, PortalConfig},
    permissions::{decide, Decision, Impact},
    tools::file,
};
use anyhow::{ensure, Context, Result};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Component, Path, PathBuf},
    time::UNIX_EPOCH,
};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkspaceImport {
    object: String,
    revision: i64,
    path: PathBuf,
    size: u64,
    modified: i64,
}

#[derive(serde::Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum CopyResult {
    Copied,
    Conflict,
    Restricted,
    TooLarge,
    Failed,
}

impl WorkspaceImport {
    fn check_source(&self) -> Result<()> {
        ensure!(self.path.is_absolute(), "Expected a local path");
        for component in self.path.components() {
            match component {
                Component::Normal(_) | Component::RootDir => (),
                #[cfg(windows)]
                Component::Prefix(prefix)
                    if matches!(
                        prefix.kind(),
                        std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)
                    ) =>
                {
                    ()
                }
                _ => anyhow::bail!("Invalid local file"),
            }
        }
        for part in self.path.ancestors().filter(|p| p.file_name().is_some()) {
            let meta = part.symlink_metadata()?;
            ensure!(!meta.is_symlink(), "Linked selection");
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
                ensure!(
                    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                    "Reparse point"
                );
            }
            if part == self.path {
                ensure!(
                    meta.is_file() && meta.len() == self.size,
                    "Selection changed"
                );
                let modified = meta.modified()?.duration_since(UNIX_EPOCH)?.as_millis();
                ensure!(
                    i64::try_from(modified)? == self.modified,
                    "Selection changed"
                );
            }
        }
        Ok(())
    }
}

impl Store {
    pub(crate) fn import_workspace_file(
        &self,
        config: &PortalConfig,
        input: WorkspaceImport,
    ) -> CopyResult {
        self.copy_selected(config, &input)
            .unwrap_or(CopyResult::Failed)
    }

    fn copy_selected(&self, config: &PortalConfig, input: &WorkspaceImport) -> Result<CopyResult> {
        let Some(root) = &self.dedicated else {
            return Ok(CopyResult::Restricted);
        };
        let name = input.path.file_name().context("Missing name")?;
        if config.security.permission_mode == PermissionMode::ReadOnly
            || root.object != input.object
            || !root.verified()
            || self.current_revision()? != input.revision
            || self.evaluate(&root.path, Impact::Create)? != Some(Decision::Allow)
            || file::validate_write_components(Path::new(name)).is_err()
        {
            return Ok(CopyResult::Restricted);
        }
        let target = root.path.join(name);
        match target.symlink_metadata() {
            Ok(_) => return Ok(CopyResult::Conflict),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        input.check_source()?;
        let source = self.inspect(&input.path)?;
        if self.evaluate(&source.path, Impact::Read)? == Some(Decision::Deny)
            || file::sensitive_read(config, &source.path)?
        {
            return Ok(CopyResult::Restricted);
        }
        let limit = config.security.max_file_size;
        if input.size > limit as u64 {
            return Ok(CopyResult::TooLarge);
        }
        let bytes = crate::bounded_file::read_single_link_checked(&source.path, limit, |handle| {
            if file_identity(handle).map_err(io::Error::other)? != source.object {
                return Err(io::Error::other("Selection changed"));
            }
            Ok(())
        })?;
        ensure!(bytes.len() as u64 == input.size, "Source changed");

        // Stage privately outside the Being's accessible tree. The published
        // file shares no identity with the source, even on the same volume.
        let stage = self
            .profile
            .join("permissions")
            .join(uuid::Uuid::new_v4().to_string());
        #[cfg(windows)]
        let mut output = crate::windows_private::create(&stage)?;
        #[cfg(unix)]
        let mut output = {
            use std::os::unix::fs::OpenOptionsExt;
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&stage)?
        };
        let result = (|| -> Result<CopyResult> {
            output.write_all(&bytes)?;
            output.sync_all()?;
            let staged = file_identity(&output)?;
            drop(output);
            input.check_source()?;
            ensure!(
                identity(&input.path)? == source.object && identity(&stage)? == staged,
                "Copy changed"
            );
            let directory = pin_directory(&root.path)?;
            let db = self.db.lock().unwrap();
            self.ready()?;
            if self.revision(&db)? != input.revision
                || file_identity(&directory)? != root.object
                || !root.verified()
                || decide(Impact::Create, true, &self.rules(&db, &root.path)?) != Decision::Allow
                || decide(Impact::Read, false, &self.rules(&db, &source.path)?) == Decision::Deny
            {
                return Ok(CopyResult::Restricted);
            }
            match publish(&stage, &directory, &target) {
                Ok(()) => Ok(CopyResult::Copied),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(CopyResult::Conflict),
                Err(e) => Err(e.into()),
            }
        })();
        if let Err(error) = fs::remove_file(&stage) {
            tracing::warn!(kind=?error.kind(), "Cannot release private copy stage");
        }
        result
    }
}

fn pin_directory(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
            FILE_SHARE_WRITE,
        };
        // Prevent the registered folder from being renamed during publication.
        options
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW);
    }
    options.open(path)
}

#[cfg(windows)]
fn publish(stage: &Path, _directory: &File, target: &Path) -> io::Result<()> {
    fs::hard_link(stage, target)
}

#[cfg(unix)]
fn publish(stage: &Path, directory: &File, target: &Path) -> io::Result<()> {
    use std::{
        ffi::CString,
        os::{fd::AsRawFd, unix::ffi::OsStrExt},
    };
    let from = CString::new(stage.as_os_str().as_bytes())?;
    let name = CString::new(target.file_name().unwrap().as_bytes())?;
    // Both strings and the verified directory descriptor outlive this syscall.
    if unsafe {
        libc::linkat(
            libc::AT_FDCWD,
            from.as_ptr(),
            directory.as_raw_fd(),
            name.as_ptr(),
            0,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::Rule;
    use serde_json::json;

    #[test]
    fn explicit_copies_do_not_grant_originals_overwrite_or_follow_links() {
        let base = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&base).unwrap();
        let base = base.canonicalize().unwrap();
        let subject = "e".repeat(64);
        let profile = base.join("profile");
        let roots = profile.join("workspaces");
        let path = roots.join("personal");
        fs::create_dir_all(&path).unwrap();
        let root = path.canonicalize().unwrap();
        let inode = super::super::workspace::inode(&root).unwrap();
        fs::write(
            roots.join(format!("{subject}.new")),
            json!({
                "name":"personal","inode":inode.to_string()
            })
            .to_string(),
        )
        .unwrap();
        let registration = profile.join("client");
        let store = Store::open(&registration, subject.clone()).unwrap();
        let mut config = PortalConfig::default();
        config.security.workspace_root = base.clone();
        let source = base.join("简报 1.txt");
        fs::write(&source, b"original").unwrap();
        let target = root.join(source.file_name().unwrap());
        let (revision, mut entry) = store.workspace(&root).unwrap();
        let input = |path: &Path| {
            let meta = path.metadata().unwrap();
            WorkspaceImport {
                object: entry.object.clone(),
                revision: store.current_revision().unwrap(),
                path: path.to_owned(),
                size: meta.len(),
                modified: meta
                    .modified()
                    .unwrap()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64,
            }
        };
        let mut different = input(&source);
        different.object = identity(&base).unwrap();
        assert_eq!(
            store.import_workspace_file(&config, different),
            CopyResult::Restricted
        );
        let mut changed = input(&source);
        changed.size += 1;
        assert_eq!(
            store.import_workspace_file(&config, changed),
            CopyResult::Failed
        );
        let mut changed_time = input(&source);
        changed_time.modified -= 1;
        assert_eq!(
            store.import_workspace_file(&config, changed_time),
            CopyResult::Failed
        );
        let folder = base.join("folder");
        fs::create_dir(&folder).unwrap();
        assert_eq!(
            store.import_workspace_file(&config, input(&folder)),
            CopyResult::Failed
        );
        let mut readonly = config.clone();
        readonly.security.permission_mode = PermissionMode::ReadOnly;
        assert_eq!(
            store.import_workspace_file(&readonly, input(&source)),
            CopyResult::Restricted
        );
        let mut small = config.clone();
        small.security.max_file_size = 1;
        assert_eq!(
            store.import_workspace_file(&small, input(&source)),
            CopyResult::TooLarge
        );
        let alias = base.join("alias");
        fs::hard_link(&source, &alias).unwrap();
        assert_eq!(
            store.import_workspace_file(&config, input(&alias)),
            CopyResult::Failed
        );
        fs::remove_file(&alias).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&source, &alias).unwrap();
            assert_eq!(
                store.import_workspace_file(&config, input(&alias)),
                CopyResult::Failed
            );
        }
        assert!(fs::read_dir(&root).unwrap().next().is_none());
        assert_eq!(
            store.import_workspace_file(&config, input(&source)),
            CopyResult::Copied
        );
        assert_eq!(store.current_revision().unwrap(), revision);
        assert_eq!(store.evaluate(&source, Impact::Read).unwrap(), None);
        assert_eq!(
            store.evaluate(&target, Impact::Read).unwrap(),
            Some(Decision::Allow)
        );
        assert_ne!(identity(&source).unwrap(), identity(&target).unwrap());
        assert_eq!(
            crate::bounded_file::read_single_link(&target, config.security.max_file_size).unwrap(),
            b"original"
        );
        fs::write(&target, b"changed").unwrap();
        assert_eq!(
            store.import_workspace_file(&config, input(&source)),
            CopyResult::Conflict
        );
        // Exercise the final no-clobber operation independently of the early
        // conflict check, as if another writer won during the private copy.
        let staged = base.join("staged");
        fs::write(&staged, b"late").unwrap();
        assert_eq!(
            publish(&staged, &pin_directory(&root).unwrap(), &target)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&source).unwrap(), b"original");
        assert_eq!(fs::read(&target).unwrap(), b"changed");
        let second = base.join("other.bin");
        fs::write(&second, b"another").unwrap();
        let stale = input(&second);
        let mut denied = store.inspect(&second).unwrap();
        denied.rule = Some(Rule::Deny);
        store.save(revision, &[denied]).unwrap();
        assert_eq!(
            store.import_workspace_file(&config, stale),
            CopyResult::Restricted
        );
        assert_eq!(
            store.import_workspace_file(&config, input(&second)),
            CopyResult::Restricted
        );
        let third = base.join("third");
        fs::write(&third, b"third").unwrap();
        for rule in [Rule::Read, Rule::Ask, Rule::DenyEdit] {
            entry.rule = Some(rule);
            store
                .save(store.current_revision().unwrap(), &[entry.clone()])
                .unwrap();
            assert_eq!(
                store.import_workspace_file(&config, input(&third)),
                CopyResult::Restricted
            );
        }
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        drop(store);
        fs::remove_dir_all(base).unwrap();
    }
}
