use super::{identity, Entry, Rule, Store};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

#[derive(serde::Deserialize)]
struct Enrollment {
    name: String,
    inode: String,
}

#[derive(Clone)]
pub(super) struct Dedicated {
    pub path: PathBuf,
    pub(super) object: String,
}

impl Dedicated {
    pub fn verified(&self) -> bool {
        self.path.canonicalize().is_ok_and(|p| p == self.path)
            && identity(&self.path).is_ok_and(|object| object == self.object)
    }

    pub fn open(db: &mut Connection, profile: &Path, subject: &str) -> Result<Option<Self>> {
        let parent = profile.join("workspaces");
        let pending = parent.join(format!("{subject}.new"));
        let existing = db
            .query_row(
                "SELECT path, object FROM dedicated_roots WHERE subject=?",
                [subject],
                |row| {
                    Ok(Self {
                        path: PathBuf::from(row.get::<_, String>(0)?),
                        object: row.get(1)?,
                    })
                },
            )
            .optional()?;
        if let Some(root) = existing {
            if pending.try_exists()? {
                ensure!(root.verified(), "Dedicated directory changed");
                fs::remove_file(pending)?;
            }
            return Ok(Some(root));
        }
        if !pending.try_exists()? {
            return Ok(None);
        }
        let invitation: Enrollment = serde_json::from_slice(&fs::read(&pending)?)?;
        let path = parent.join(&invitation.name);
        ensure!(
            path.parent() == Some(parent.as_path())
                && path.canonicalize()? == path
                && path.symlink_metadata()?.is_dir(),
            "Invalid dedicated directory"
        );
        let object = identity(&path)?;
        ensure!(
            inode(&path)?.to_string() == invitation.inode && fs::read_dir(&path)?.next().is_none(),
            "Only a newly created empty directory can be registered"
        );
        let tx = db.transaction()?;
        let location = path.to_str().context("Invalid directory")?;
        tx.execute(
            "INSERT INTO dedicated_roots VALUES(?,?,?)",
            params![subject, location, object],
        )?;
        tx.execute(
            "INSERT INTO rules VALUES(?,?,?,?)",
            params![
                subject,
                object,
                location,
                serde_json::to_string(&Rule::Edit)?
            ],
        )?;
        tx.execute(
            "UPDATE subjects SET revision=revision+1 WHERE subject=?",
            [subject],
        )?;
        ensure!(identity(&path)? == object, "Dedicated directory replaced");
        tx.commit()?;
        fs::remove_file(pending)?;
        Ok(Some(Self { path, object }))
    }
}

#[cfg(unix)]
pub(super) fn inode(path: &Path) -> Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(path.symlink_metadata()?.ino())
}

#[cfg(windows)]
pub(super) fn inode(path: &Path) -> Result<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let handle = same_file::Handle::from_path(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // Match the file index returned by Node's bigint lstat for the same open directory.
    if unsafe { GetFileInformationByHandle(handle.as_file().as_raw_handle().cast(), &mut info) }
        == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok((u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow))
}

impl Store {
    pub fn is_dedicated(&self, path: &Path) -> bool {
        self.dedicated
            .as_ref()
            .is_some_and(|root| root.path == path && root.verified())
    }

    fn staged_change(&self, path: &Path) -> Result<Option<String>> {
        let file = self.profile.join("workspace-pending.json");
        if !file.try_exists()? {
            return Ok(None);
        }
        let staged: serde_json::Value = serde_json::from_slice(&fs::read(file)?)?;
        let change = &staged["workspaceChange"];
        ensure!(
            change["subject"] == self.subject,
            "Workspace subject changed"
        );
        let target = Path::new(
            staged["settings"]["workspace"]
                .as_str()
                .context("Invalid workspace")?,
        );
        if target.canonicalize()? != path {
            return Ok(None);
        }
        Ok(Some(
            change["id"]
                .as_str()
                .context("Invalid workspace change")?
                .to_owned(),
        ))
    }

    // Desktop confirmed sharing this exact directory for the new subject.
    // Keep the original registration and all rules tied to their original owners.
    pub fn share_workspace(&mut self, path: &Path, pin: &str) -> Result<()> {
        #[derive(serde::Deserialize)]
        struct Pin { path: PathBuf, inode: String }
        let pin: Pin = serde_json::from_str(pin)?;
        let path = path.canonicalize()?;
        let parent = self.profile.join("workspaces");
        let name = path.strip_prefix(&parent)?.components().next().context("Missing workspace")?;
        let root = parent.join(name);
        let location = root.to_str().context("Invalid directory")?;
        let object: String = self.db.lock().unwrap().query_row(
            "SELECT object FROM dedicated_roots WHERE path=?", [location], |r| r.get(0)
        )?;
        ensure!(pin.path.canonicalize()? == path && path.is_dir() && inode(&path)?.to_string() == pin.inode
            && (Dedicated {path:root, object}).verified(), "Shared workspace changed");
        self.dedicated = Some(Dedicated {object: identity(&path)?, path});
        Ok(())
    }

    pub fn bind_workspace(self, path: &Path) -> Result<Self> {
        let path = path.canonicalize()?;
        if path.starts_with(self.profile.join("workspaces")) {
            self.check_path(&path)?;
        }
        if let Some(id) = self.staged_change(&path)? {
            let committed = self.db.lock().unwrap().query_row(
                "SELECT EXISTS(SELECT 1 FROM workspace_commits WHERE subject=? AND id=?)",
                params![self.subject, id],
                |row| row.get::<_, bool>(0),
            )?;
            self.switching.store(!committed, Ordering::Release);
        }
        Ok(self)
    }

    pub fn commit_workspace(
        &self,
        path: &Path,
        id: &str,
        revision: i64,
        entry: Entry,
    ) -> Result<()> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure!(
            self.switching.load(Ordering::Acquire)
                && !self.suspended.load(Ordering::Acquire)
                && self.revision(&tx)? == revision
                && self.staged_change(&entry.path)?.as_deref() == Some(id),
            "Workspace change expired"
        );
        let actual = self.inspect(path)?;
        ensure!(
            actual.path.is_dir() && entry.object == actual.object && actual.path == entry.path,
            "Workspace changed"
        );
        let rules = self.rules(&tx, &actual.path)?;
        ensure!(!rules.contains(&Rule::Deny), "Workspace prohibited");
        let effective = if rules.contains(&Rule::DenyEdit) {
            Some(Rule::DenyEdit)
        } else {
            rules.first().copied()
        };
        if effective != entry.rule {
            ensure!(
                !matches!(effective, Some(Rule::Ask | Rule::DenyEdit))
                    && matches!(entry.rule, Some(Rule::Read | Rule::Edit)),
                "Workspace permission cannot be restored here"
            );
            self.apply_rules(&tx, revision, &[entry])?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO workspace_commits VALUES(?,?)",
            params![self.subject, id],
        )?;
        tx.commit()?;
        self.switching.store(false, Ordering::Release);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::{Decision, Impact};
    use serde_json::json;

    struct TestDirectory(PathBuf);
    impl TestDirectory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TestDirectory {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
    fn stage(profile: &Path, subject: &str, path: &Path, id: &str) {
        fs::write(
            profile.join("workspace-pending.json"),
            json!({
                "workspaceChange":{"subject":subject,"id":id},
                "settings":{"workspace":path}
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn enrolled_empty_root_is_scoped_revocable_and_cannot_be_replaced() {
        let tmp = TestDirectory::new();
        let profile = tmp.0.join("profile");
        fs::create_dir(&profile).unwrap();
        let profile = profile.canonicalize().unwrap();
        let file = profile.join("client");
        let subject = "a".repeat(64);
        let roots = profile.join("workspaces");
        let path = roots.join("new");
        fs::create_dir_all(&path).unwrap();
        let pending = roots.join(format!("{subject}.new"));
        fs::write(
            &pending,
            json!({"name":"new","inode":inode(&path).unwrap().to_string()}).to_string(),
        )
        .unwrap();
        let copy = path.join("copy");
        fs::write(&copy, b"preexisting").unwrap();
        assert!(Store::open(&file, subject.clone()).is_err());
        fs::remove_file(&copy).unwrap();
        let store = Store::open(&file, subject.clone())
            .unwrap()
            .bind_workspace(&path)
            .unwrap();
        assert!(!pending.exists());
        drop(store);
        {
            let mut other = Store::open(&file, "b".repeat(64)).unwrap();
            let pin = json!({"path":path,"inode":inode(&path).unwrap().to_string()});
            assert!(other.check_path(&path).is_err());
            assert!(other.share_workspace(&path, &json!({"path":path,"inode":"bad"}).to_string()).is_err());
            other.share_workspace(&path, &pin.to_string()).unwrap();
            assert!(other.check_path(&path).is_ok());
            assert!(other.check_path(&profile).is_err());
            assert_eq!(other.workspace(&path).unwrap().1.rule, None);
        }
        let store = Store::open(&file, subject.clone()).unwrap().bind_workspace(&path).unwrap();
        assert_eq!(
            store.evaluate(&copy, Impact::Create).unwrap(),
            Some(Decision::Allow)
        );
        let (req, ask) = store
            .prepare(
                "task",
                false,
                Some("route"),
                None,
                None,
                None,
                &path,
                &copy,
                None,
                json!({"path":copy,"create_only":true,"content":"ok"}),
            )
            .unwrap();
        assert!(!ask);
        fs::write(&copy, b"user copy").unwrap();
        assert_eq!(
            store.evaluate(&copy, Impact::Read).unwrap(),
            Some(Decision::Allow)
        );
        assert_eq!(
            store.evaluate(&copy, Impact::Append).unwrap(),
            Some(Decision::Allow)
        );
        assert_eq!(
            store.evaluate(&copy, Impact::ProtectedReplace).unwrap(),
            Some(Decision::Confirm)
        );
        assert!(store.evaluate(&file, Impact::Read).is_err());
        let (revision, mut entry) = store.workspace(&path).unwrap();
        entry.rule = Some(Rule::Read);
        store.save(revision, &[entry.clone()]).unwrap();
        assert_eq!(
            store.evaluate(&copy, Impact::Append).unwrap(),
            Some(Decision::Ask)
        );
        assert!(store.claim(&req).is_err());
        entry.rule = Some(Rule::Ask);
        store.save(revision + 1, &[entry]).unwrap();
        drop(store);
        assert!(Store::open(&file, "b".repeat(64))
            .unwrap()
            .bind_workspace(&path)
            .is_err());
        let store = Store::open(&file, subject.clone()).unwrap();
        assert_eq!(
            store.evaluate(&copy, Impact::Read).unwrap(),
            Some(Decision::Ask)
        );
        let moved = tmp.0.join("moved");
        fs::rename(&path, &moved).unwrap();
        assert!(store
            .evaluate(&moved.canonicalize().unwrap(), Impact::Read)
            .is_err());
        fs::create_dir(&path).unwrap();
        assert!(store.evaluate(&path, Impact::Create).is_err());
        drop(store);
        assert!(Store::open(&file, subject)
            .unwrap()
            .bind_workspace(&path)
            .is_err());
    }

    #[test]
    fn position_and_rule_have_one_commit_point() {
        let tmp = TestDirectory::new();
        let profile = tmp.0.join("profile");
        fs::create_dir(&profile).unwrap();
        let file = profile.join("client");
        let path = tmp.0.join("chosen");
        fs::create_dir(&path).unwrap();
        let subject = "b".repeat(64);
        stage(&profile, &subject, &path, "op");
        let store = Store::open(&file, subject.clone())
            .unwrap()
            .bind_workspace(&path)
            .unwrap();
        let (revision, mut entry) = store.workspace(&path).unwrap();
        entry.rule = Some(Rule::Read);
        assert!(store.current_revision().is_err());
        assert!(store
            .commit_workspace(&path, "other", revision, entry.clone())
            .is_err());
        assert!(store
            .commit_workspace(&path, "op", revision + 1, entry.clone())
            .is_err());
        store.db.lock().unwrap().execute_batch("CREATE TRIGGER fail BEFORE INSERT ON workspace_commits BEGIN SELECT RAISE(ABORT,'failure'); END;").unwrap();
        assert!(store
            .commit_workspace(&path, "op", revision, entry.clone())
            .is_err());
        assert_eq!(store.workspace(&path).unwrap().1.rule, None);
        store
            .db
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail;")
            .unwrap();
        store
            .commit_workspace(&path, "op", revision, entry.clone())
            .unwrap();
        assert_eq!(store.current_revision().unwrap(), revision + 1);
        assert!(store
            .commit_workspace(&path, "op", revision, entry)
            .is_err());
        drop(store);
        let store = Store::open(&file, subject)
            .unwrap()
            .bind_workspace(&path)
            .unwrap();
        assert_eq!(store.current_revision().unwrap(), revision + 1);
        assert_eq!(store.workspace(&path).unwrap().1.rule, Some(Rule::Read));
    }
}
