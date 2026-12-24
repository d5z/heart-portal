//! Private, single-owner store. The Desktop process supplies the account partition,
//! never a tool or an approval reply. SQLite transactions never span an await.
pub(crate) mod devices;
mod workspace;
pub(crate) mod access;
mod callbacks;
mod import;
mod conflict;
pub(crate) use import::WorkspaceImport;
use workspace::Dedicated;
use super::{decide, Decision, Impact, Rule};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Answer {
    #[serde(skip)]
    UpgradeFolder,
    Deny,
    Once,
    Always,
}

// Only the built-in executor can mint these scopes. A new object has no
// identity yet, so a durable create grant names its immediate directory.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Scope {
    route: String,
    root: String,
    object: String,
    path: PathBuf,
    operation: String,
}

impl Scope {
    fn policy(&self, store: &Store, db: &Connection) -> Result<Decision> {
        let impact = match self.operation.as_str() {
            "create" => Impact::Create,
            "append" => Impact::Append,
            "portal_file_read" | "portal_file_list" | "portal_search" => Impact::Read,
            _ => anyhow::bail!("Invalid saved operation"),
        };
        Ok(decide(impact, false, &store.rules(db, &self.path)?))
    }
}

pub(crate) struct Store {
    pub chats: super::chat::Chats,
    // Relay routing identity is shared by chat and task bridges, including --name overrides.
    pub device_place: String,
    callback_sends: Mutex<std::collections::HashSet<String>>,
    device_tasks: Mutex<std::collections::HashMap<String, std::sync::Weak<crate::subagent::TaskState>>>,
    // One live switch for this subject, shared by the relay and task bridges.
    pub commands: std::sync::OnceLock<tokio::sync::watch::Sender<bool>>,
    access: access::Access,
    db: Mutex<Connection>,
    subject: String,
    profile: PathBuf,
    dedicated: Option<Dedicated>,
    switching: AtomicBool,
    suspended: AtomicBool,
    _owner: File,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub path: PathBuf,
    pub object: String,
    pub rule: Option<Rule>, // None explicitly removes the override. Ask revokes inheritance.
}

impl Entry {
    pub(crate) fn review_key(&self, revision: i64, mode: i64) -> (&Self, i64, i64) {
        (self, revision, mode)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Request {
    // A borrowed conversation grant is never serialized as task consent.
    #[serde(skip)]
    pub sandbox_grant: std::sync::OnceLock<(String, String)>,
    #[serde(skip)]
    pub task_access: Option<std::sync::Arc<crate::tools::exec::TaskAccess>>,
    #[serde(skip)]
    pub project: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub existing: Option<Existing>,
    pub id: String,
    pub task: String,
    // A task-specific ceiling must survive parking and restart. Keep existing
    // serialized snapshots byte-compatible when no override was requested.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supervised: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    route: Option<String>,
    pub revision: i64,
    // Business confirmations belong to the mode under which they were shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_revision: Option<i64>,
    pub workspace: PathBuf,
    root: String,
    pub target: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_number: Option<u32>,
    parent: String,
    directory: PathBuf,
    pub expires: Option<u64>,
    pub arguments: serde_json::Value,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub(crate) struct Existing {
    // Set by the engine plan only. Old pending confirmations keep their original scope.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    ordinary_edit: bool,
    pub tool: String,
    pub destination: Option<PathBuf>,
    object: String,
    size: u64,
    modified: std::time::SystemTime,
}

impl Existing {
    pub fn capture(tool: &str, path: &Path, destination: Option<PathBuf>, impact: Impact) -> Result<Self> {
        let meta = path.symlink_metadata()?;
        ensure!(meta.is_file() || meta.is_dir(), "Invalid file target");
        Ok(Self {
            tool: tool.to_owned(),
            ordinary_edit: impact == Impact::Modify,
            destination,
            object: identity(path)?,
            size: meta.len(),
            modified: meta.modified()?,
        })
    }
}

// A directory approval never overrides a narrower child restriction.
// Capture the policy once per traversal, before walking on a blocking thread.
pub(crate) struct ReadFilter {
    dedicated: Option<Dedicated>,
    profile: PathBuf,
    changed: tokio::sync::watch::Receiver<()>,
    restricted: std::collections::HashSet<String>,
}
impl ReadFilter {
    pub(crate) fn includes(&self, path: &Path) -> bool {
        !self.changed.has_changed().unwrap_or(true) && (!path.starts_with(&self.profile)
            || self.dedicated.as_ref().is_some_and(|root| path.starts_with(&root.path) && root.verified()))
            && (self.restricted.is_empty()
                || identity(path).is_ok_and(|id| !self.restricted.contains(&id)))
    }
}

pub(crate) fn identity(path: &Path) -> Result<String> {
    let handle = same_file::Handle::from_path(path)?;
    file_identity(handle.as_file())
}

pub(crate) fn file_identity(file: &std::fs::File) -> Result<String> {
    let meta = file.metadata()?;
    ensure!(
        meta.is_dir() || meta.is_file(),
        "Expected a local file or directory"
    );
    #[cfg(windows)]
    {
        use std::os::windows::{fs::MetadataExt, io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{
            FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
        };
        let mut info = FILE_ID_INFO::default();
        // The buffer matches FileIdInfo and the handle remains live for the call.
        if unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                (&mut info as *mut FILE_ID_INFO).cast(),
                std::mem::size_of_val(&info) as u32,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        ensure!(
            info.FileId.Identifier != [0; 16],
            "Missing stable file identity"
        );
        Ok(format!(
            "{}:{:02x?}:{}",
            info.VolumeSerialNumber,
            info.FileId.Identifier,
            meta.creation_time()
        ))
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(format!(
            "{}:{}:{:?}",
            meta.dev(),
            meta.ino(),
            meta.created()?.duration_since(std::time::UNIX_EPOCH)?
        ))
    }
}

fn existing_directory(target: &Path) -> Result<PathBuf> {
    let mut directory = target.parent().context("Missing destination directory")?;
    while !directory.try_exists()? {
        directory = directory
            .parent()
            .context("Missing destination directory")?;
    }
    ensure!(
        directory.is_dir() && directory.canonicalize()? == directory,
        "Invalid destination directory"
    );
    Ok(directory.into())
}

impl Request {
    pub fn tool(&self) -> &str {
        self.existing
            .as_ref()
            .map_or("portal_file_write", |e| &e.tool)
    }
    pub fn destination(&self) -> Option<&Path> {
        self.existing
            .as_ref()
            .and_then(|e| e.destination.as_deref())
    }
    pub fn impact(&self) -> Impact {
        match self.tool() {
            "portal_file_write" if self.existing.is_none() => Impact::Create,
            "portal_file_write"
                if self
                    .arguments
                    .get("append")
                    .and_then(crate::tools::value_as_bool)
                    == Some(true) =>
            {
                Impact::Append
            }
            "portal_file_write" | "portal_file_edit" if self.existing.as_ref().is_some_and(|e| e.ordinary_edit) => Impact::Modify,
            "portal_file_write" | "portal_file_edit" => Impact::ProtectedReplace,
            _ => Impact::Read,
        }
    }
    // Ordinary edits share the chat review scope, independent of the editor.
    // The ledger index already includes the subject and task.
    fn edit_review_key(&self, mode_revision: i64) -> Result<Option<String>> {
        let (Some(existing), Some(Rule::Edit), None) =
            (&self.existing, self.impact().file_rule(), self.destination())
        else {
            return Ok(None);
        };
        let entry = Entry {
            path: self.target.clone(),
            object: existing.object.clone(),
            rule: Some(Rule::Edit),
        };
        Ok(Some(serde_json::to_string(&entry.review_key(self.revision, mode_revision))?))
    }

    fn scope(&self) -> Option<Scope> {
        let route = self.route.as_ref().filter(|key| !key.is_empty())?;
        let (object, path, operation) = match (self.impact(), &self.existing) {
            (Impact::Create, None)
                if self.target.parent() == Some(&self.directory)
                    && self.directory.starts_with(self.sandbox_root()) =>
            {
                (&self.parent, &self.directory, "create")
            }
            (Impact::Append, Some(info)) => (&info.object, &self.target, "append"),
            (Impact::Read, Some(info))
                if matches!(
                    self.tool(),
                    "portal_file_read" | "portal_file_list" | "portal_search"
                ) =>
            {
                (&info.object, &self.target, self.tool())
            }
            _ => return None,
        };
        Some(Scope {
            route: route.clone(),
            root: self.root.clone(),
            object: object.clone(),
            path: path.clone(),
            operation: operation.into(),
        })
    }

    pub fn prompt(&self) -> Result<String> {
        let resource = self.route.is_some() && self.copy_number.is_none() && self.impact() != Impact::ProtectedReplace;
        let args = crate::tools::approval_arguments(self.tool(), &self.arguments, resource);
        let payload = serde_json::json!({"tool":self.tool(),"arguments":args,
            "resumed":self.task_access.is_none(),
            "rememberPath":self.scope().map(|scope|scope.path),
            "destination":self.destination(),"confirmReplacement":self.impact()==Impact::ProtectedReplace,
            "workspace":self.workspace,"target":self.target,"isolation":"file-scope",
            "requestId":self.id,"taskId":self.task,"revision":self.revision,
            "reason":if self.existing.is_none(){"Create a new file without replacing existing content"}else{"Review this task file operation"}})
        .to_string();
        ensure!(
            payload.len() <= crate::tools::APPROVAL_LIMIT,
            "Approval request too large"
        );
        Ok(payload)
    }

    pub fn sandbox_root(&self) -> &Path {
        self.project.as_deref().unwrap_or(&self.workspace)
    }

    // Older concurrent copies have no batch ID. Review their fixed source /
    // destination pairs together, without creating a reusable directory grant.
    pub fn same_review(&self, other: &Self) -> bool {
        if self.task != other.task || self.revision != other.revision
            || self.workspace != other.workspace || self.root != other.root || self.batch != other.batch {
            return false;
        }
        if self.batch.is_some() || self.id == other.id { return true; }
        // The first copy into a missing directory changes its siblings' parent
        // snapshots. Refresh those only on the next explicit continuation.
        self.route == other.route && [self, other].iter().all(|req| {
            req.copy_number.is_none()
                && req.destination().and_then(Path::parent).is_some_and(Path::is_dir)
        })
    }

    pub fn shareable(&self, store: &Store) -> Result<bool> {
        Ok(self.copy_number.is_none()
            && self.target.starts_with(self.sandbox_root())
            && (self.scope().is_some() || (self.impact() == Impact::Modify && self.route.is_some()))
            && store.directory_review(self.sandbox_root(), &self.target)?)
    }

    pub fn project_read(&self) -> bool {
        self.impact() == Impact::Read && self.scope().is_some()
    }

    pub fn verify(&self) -> Result<()> {
        ensure!(
            self.arguments["path"].as_str().map(Path::new) == Some(self.target.as_path())
                && (self.existing.is_some() || self.arguments["create_only"] == true),
            "Invalid file snapshot"
        );
        if let Some(info) = &self.existing {
            let meta = self.target.symlink_metadata()?;
            // Read/list/search request the current contents of this object.
            // Copying or modifying data still requires the exact version.
            let live_read = matches!(self.tool(), "portal_file_read" | "portal_file_list" | "portal_search")
                && self.destination().is_none();
            ensure!(
                self.target.canonicalize()? == self.target
                    && identity(&self.target)? == info.object
                    && (live_read || (meta.len() == info.size && meta.modified()? == info.modified)),
                "Reviewed object changed"
            );
        }
        let parent = existing_directory(self.destination().unwrap_or(&self.target))?;
        ensure!(
            self.workspace.canonicalize()? == self.workspace
                && identity(&self.workspace)? == self.root
                && parent == self.directory
                && identity(&parent)? == self.parent
                && (self.existing.is_some() || self.copy_number.is_some() || !self.target.try_exists()?)
                && !self
                    .destination()
                    .map(Path::try_exists)
                    .transpose()?
                    .unwrap_or(false),
            "The workspace, parent or destination has changed. Review the operation again."
        );
        ensure!(
            self.expires
                .is_none_or(|end| crate::subagent::ledger::now_ms() < end),
            "Task expired"
        );
        Ok(())
    }
}

impl Store {
    pub fn open(registration: &Path, subject: String) -> Result<Self> {
        ensure!(
            subject.len() == 64 && subject.bytes().all(|c| c.is_ascii_hexdigit()),
            "Invalid permission subject"
        );
        let profile = registration
            .parent()
            .context("Missing profile")?
            .canonicalize()?;
        let dir = profile.join("permissions");
        std::fs::create_dir_all(&dir)?;
        #[cfg(windows)]
        crate::windows_private::protect_directory(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                dir.symlink_metadata()?.is_dir(),
                "Invalid permission directory"
            );
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let owner = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("owner.lock"))?;
        owner
            .try_lock()
            .context("Another managed Portal owns this permission store")?;
        let mut db = Connection::open(dir.join("permissions.sqlite3"))?;
        db.execute_batch("PRAGMA synchronous=FULL;
            PRAGMA foreign_keys=ON;
            PRAGMA secure_delete=ON;
            CREATE TABLE IF NOT EXISTS subjects(subject TEXT PRIMARY KEY, revision INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS dedicated_roots(subject TEXT PRIMARY KEY, path TEXT NOT NULL UNIQUE, object TEXT NOT NULL UNIQUE);
            CREATE TABLE IF NOT EXISTS workspace_commits(subject TEXT PRIMARY KEY, id TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS pending_changes(subject TEXT PRIMARY KEY, entries TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS rules(subject TEXT, object TEXT, path TEXT NOT NULL, choice TEXT NOT NULL,
                PRIMARY KEY(subject,object));
            CREATE TABLE IF NOT EXISTS file_grants(
                subject TEXT, id TEXT, scope TEXT NOT NULL, task TEXT NOT NULL,
                PRIMARY KEY(subject,id), UNIQUE(subject,scope,task));
            CREATE TABLE IF NOT EXISTS grant_details(
                subject TEXT, id TEXT, blocked INTEGER NOT NULL DEFAULT 0, last_used INTEGER, last_task TEXT,
                PRIMARY KEY(subject,id), FOREIGN KEY(subject,id) REFERENCES file_grants(subject,id) ON DELETE CASCADE);
            CREATE TABLE IF NOT EXISTS device_settings(subject TEXT PRIMARY KEY, policy TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS tool_migrations(subject TEXT, catalog TEXT, PRIMARY KEY(subject,catalog));
            CREATE TABLE IF NOT EXISTS tool_choices(subject TEXT, slot TEXT, installation TEXT NOT NULL,
                enabled INTEGER NOT NULL, revision INTEGER NOT NULL, PRIMARY KEY(subject,slot));
            CREATE TABLE IF NOT EXISTS disabled_kit_tools(subject TEXT, installation TEXT, tool TEXT,
                PRIMARY KEY(subject,installation,tool));
            CREATE TABLE IF NOT EXISTS operation_grants(
                subject TEXT, scope BLOB, ceiling INTEGER NOT NULL, PRIMARY KEY(subject,scope));
            CREATE TABLE IF NOT EXISTS operation_details(
                subject TEXT, scope BLOB, id TEXT NOT NULL UNIQUE, tool TEXT, origin TEXT, saved INTEGER, label TEXT,
                PRIMARY KEY(subject,scope), FOREIGN KEY(subject,scope) REFERENCES operation_grants ON DELETE CASCADE);
            CREATE TEMP TABLE revoked_operations(scope BLOB PRIMARY KEY, version INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS callback_attempts(
                subject TEXT, event TEXT, fingerprint BLOB NOT NULL, outcome TEXT NOT NULL,
                PRIMARY KEY(subject,event));
            CREATE TABLE IF NOT EXISTS operations(subject TEXT, id TEXT, task TEXT, target TEXT, state TEXT NOT NULL,
                snapshot TEXT, PRIMARY KEY(subject,id));
            CREATE UNIQUE INDEX IF NOT EXISTS outstanding ON operations(subject,task,target)
                WHERE state IN ('pending','approved','attempt','unknown','created','denied');")?;
        db.execute("INSERT OR IGNORE INTO subjects VALUES (?1,0)", [&subject])?;
        if !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('operation_details') WHERE name='label')",
            [], |row| row.get::<_, bool>(0),
        )? {
            db.execute("ALTER TABLE operation_details ADD COLUMN label TEXT", [])?;
        }
        // Older grants contain only a digest. Keep them individually revocable without inventing labels.
        db.execute(
            "INSERT OR IGNORE INTO operation_details(subject,scope,id)
             SELECT subject,scope,'op:'||lower(hex(randomblob(16))) FROM operation_grants WHERE subject=?",
            [&subject],
        )?;
        // No other engine can be holding a live attempt after the owner lock.
        db.execute(
            "UPDATE operations SET state='unknown',snapshot=NULL WHERE state='attempt'",
            [],
        )?;
        let suspended = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pending_changes WHERE subject=?)",
            [&subject],
            |r| r.get(0),
        )?;
        // An overwrite confirmation cannot outlive its original process.
        let store = Self {
            dedicated: Dedicated::open(&mut db,&profile,&subject)?,
            switching: AtomicBool::new(false),
            suspended: AtomicBool::new(suspended),
            chats: Default::default(),
            device_place: String::new(),
            callback_sends: Default::default(),
            device_tasks: Default::default(),
            commands: Default::default(),
            access: access::Access::open(&db,&subject,&dir)?,
            db: Mutex::new(db),
            subject,
            profile,
            _owner: owner,
        };
        store.recover_access_mode()?;
        for (request, approved) in store.waiting()? {
            if approved && request.impact() == Impact::ProtectedReplace {
                store.expire_confirmation(&request)?;
            }
        }
        Ok(store)
    }

    fn revision(&self, db: &Connection) -> Result<i64> {
        Ok(db.query_row(
            "SELECT revision FROM subjects WHERE subject=?",
            [&self.subject],
            |r| r.get(0),
        )?)
    }

    // Tool settings have independent revisions. Editing one must not invalidate
    // file approvals or the user's open settings for another installation.
    pub(crate) fn tool_choices(
        &self,
        catalog: &str,
        legacy: bool,
        complete: bool,
        items: &mut [super::ToolChoice],
        update: super::ToolUpdate<'_>,
    ) -> Result<()> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let migrated: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM tool_migrations WHERE subject=? AND catalog=?)",
            params![self.subject, catalog],
            |row| row.get(0),
        )?;
        let mut changed = false;
        for item in items {
            if !migrated && !legacy {
                tx.execute(
                    "INSERT OR IGNORE INTO tool_choices VALUES(?,?,?,0,0)",
                    params![self.subject, item.slot, item.id],
                )?;
            }
            if let Some((installation,enabled,revision))=tx.query_row(
                "SELECT installation,enabled,revision FROM tool_choices WHERE subject=? AND slot=?",
                params![self.subject,item.slot],|row|Ok((row.get::<_,String>(0)?,row.get::<_,bool>(1)?,row.get::<_,i64>(2)?))
            ).optional()? {
                item.enabled=enabled && installation==item.id;
                item.revision=revision;
            }
            // Existing installations keep their declared tools. Only explicit exclusions
            // are stored, separately from the application switch.
            if !item.tools.is_empty() {
                let mut query = tx.prepare_cached(
                    "SELECT tool FROM disabled_kit_tools WHERE subject=? AND installation=?",
                )?;
                let mut rows = query.query(params![self.subject, item.id])?;
                while let Some(row) = rows.next()? {
                    if let Some(enabled) = item.tools.get_mut(&row.get::<_, String>(0)?) {
                        *enabled = false;
                    }
                }
            }
            if let Some((_, revision, change)) = update.filter(|(id, _, _)| *id == item.id) {
                ensure!(!changed && revision == item.revision, "Tool choice changed");
                match change {
                    super::ToolChange::App(enabled) => {
                        ensure!(enabled != item.enabled, "Tool choice changed");
                        item.enabled = enabled;
                    }
                    super::ToolChange::Tools(names, enabled) => {
                        ensure!(item.enabled && !names.is_empty(), "Kit disabled or empty selection");
                        for name in names {
                            let current = item.tools.get_mut(name).context("Unknown kit tool")?;
                            ensure!(*current != enabled, "Tool choice changed");
                            tx.execute(
                                if enabled {
                                    "DELETE FROM disabled_kit_tools WHERE subject=? AND installation=? AND tool=?"
                                } else {
                                    "INSERT INTO disabled_kit_tools VALUES(?,?,?)"
                                },
                                params![self.subject, item.id, name],
                            )?;
                            *current = enabled;
                        }
                    }
                }
                item.revision += 1;
                tx.execute(
                    "INSERT OR REPLACE INTO tool_choices VALUES(?,?,?,?,?)",
                    params![self.subject, item.slot, item.id, item.enabled, item.revision],
                )?;
                changed = true;
            }
        }
        ensure!(update.is_none() || changed, "Installation changed");
        if complete && !migrated {
            tx.execute(
                "INSERT INTO tool_migrations VALUES(?,?)",
                params![self.subject, catalog],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn subject(&self) -> &str {
        &self.subject
    }

    pub fn workspace(&self, path: &Path) -> Result<(i64, Entry)> {
        let mut entry = self.inspect(path)?;
        ensure!(entry.path.is_dir(), "Invalid workspace");
        let db = self.db.lock().unwrap();
        let rules = self.rules(&db, &entry.path)?;
        entry.rule = if rules.contains(&Rule::Deny) {
            Some(Rule::Deny)
        } else if rules.contains(&Rule::DenyEdit) {
            Some(Rule::DenyEdit)
        } else {
            rules.first().copied()
        };
        Ok((self.revision(&db)?, entry))
    }

    pub fn inspect(&self, path: &Path) -> Result<Entry> {
        let path = path.canonicalize()?;
        self.check_path(&path)?;
        Ok(Entry {
            object: identity(&path)?,
            path,
            rule: None,
        })
    }

    pub fn check_path(&self, path: &Path) -> Result<()> {
        ensure!(
            !path.starts_with(&self.profile)
                || self.dedicated.as_ref().is_some_and(|root| path.starts_with(&root.path) && root.verified()),
            "Desktop profile is private"
        );
        Ok(())
    }

    // Resolve the nearest configured directory by the same object identity used for file rules.
    // A location selects a working root only. The actual operation still goes through policy.
    pub(crate) fn configured_folder(&self, target: &Path) -> Result<Option<PathBuf>> {
        let db = self.db.lock().unwrap();
        self.ready()?;
        self.check_path(target)?;
        let mut query = db.prepare("SELECT choice FROM rules WHERE subject=? AND object=?")?;
        for folder in target.ancestors().filter(|p| p.is_dir()) {
            let rule: Option<String> = query.query_row(params![self.subject, identity(folder)?],
                |row| row.get(0)).optional()?;
            if let Some(rule) = rule {
                return Ok(matches!(serde_json::from_str::<Rule>(&rule)?, Rule::Read | Rule::Edit)
                    .then(|| folder.to_owned()));
            }
        }
        Ok(None)
    }

    pub fn project_candidate(&self, path: &Path) -> Result<bool> {
        if !path.is_dir() || path.parent().is_none() || self.profile.starts_with(path)
            || path.starts_with(&self.profile) || crate::tools::file::validate_write_components(
                path.strip_prefix(path.ancestors().last().unwrap())?).is_err() {
            return Ok(false);
        }
        Ok(!matches!(self.workspace(path)?.1.rule, Some(Rule::Deny | Rule::DenyEdit)))
    }

    // An ask at the project root is the directory review itself. A more
    // specific rule still needs its own decision.
    pub fn directory_review(&self, root: &Path, target: &Path) -> Result<bool> {
        let db = self.db.lock().unwrap();
        let rules = self.rules(&db, target)?;
        Ok(rules.is_empty() || (target.starts_with(root)
            && !rules.iter().any(|r| matches!(r, Rule::Deny | Rule::DenyEdit))
            && rules == self.rules(&db, root)?))
    }

    // A reviewed session directory is not a grant. Every tool still checks its own scope.
    pub(crate) fn task_directory(&self, path: &Path, object: &str, revision: Option<i64>) -> Result<()> {
        let entry = self.inspect(path)?;
        let db = self.db.lock().unwrap();
        self.ready()?;
        ensure!(entry.path == path && path.is_dir() && entry.object == object,
            "Selected folder changed");
        if let Some(expected) = revision {
            ensure!(self.revision(&db)? == expected, "Permission changed");
        }
        ensure!(!self.rules(&db,path)?.contains(&Rule::Deny), "Folder access prohibited");
        Ok(())
    }

    fn direct_rule(&self, db: &Connection, entry: &Entry) -> Result<Option<Rule>> {
        let direct: Option<String> = db
            .query_row(
                "SELECT choice FROM rules WHERE subject=? AND object=?",
                params![self.subject, entry.object],
                |r| r.get(0),
            )
            .optional()?;
        Ok(direct.as_deref().map(serde_json::from_str).transpose()?)
    }

    pub(crate) fn folder_upgrade(&self, root: &Path) -> Result<Option<Entry>> {
        let mut entry = self.inspect(root)?;
        let db = self.db.lock().unwrap();
        if self.direct_rule(&db, &entry)? != Some(Rule::Read) { return Ok(None); }
        entry.rule = Some(Rule::Edit);
        Ok(Some(entry))
    }

    pub fn resource(&self, path: &Path) -> Result<serde_json::Value> {
        let entry = self.inspect(path)?;
        let db = self.db.lock().unwrap();
        let rule = self.direct_rule(&db, &entry)?;
        let rules = self.rules(&db, &entry.path)?;
        let parents = rules
            .get(usize::from(rule.is_some())..)
            .context("Resource changed")?;
        let parent = if parents.contains(&Rule::Deny) {
            Some(Rule::Deny)
        } else if parents.contains(&Rule::DenyEdit) {
            Some(Rule::DenyEdit)
        } else {
            parents.first().copied()
        };
        Ok(
            serde_json::json!({"revision":self.revision(&db)?,"dedicated":self.is_dedicated(&entry.path),"directory":entry.path.is_dir(),"entry":Entry{rule,..entry},"parent":parent}),
        )
    }

    pub fn settings(&self) -> Result<(i64, Vec<Entry>)> {
        let db = self.db.lock().unwrap();
        let mut query =
            db.prepare("SELECT object,path,choice FROM rules WHERE subject=? ORDER BY path")?;
        let mut rows = query.query([&self.subject])?;
        let mut entries = Vec::new();
        while let Some(row) = rows.next()? {
            entries.push(Entry {
                object: row.get(0)?,
                path: PathBuf::from(row.get::<_, String>(1)?),
                rule: Some(serde_json::from_str(&row.get::<_, String>(2)?)?),
            });
        }
        Ok((self.revision(&db)?, entries))
    }

    #[cfg(test)]
    pub fn save(&self, revision: i64, entries: &[Entry]) -> Result<i64> {
        Ok(self.save_rules(revision, entries)?.0)
    }

    pub fn save_rules(&self, revision: i64, entries: &[Entry]) -> Result<(i64, access::PendingExits)> {
        ensure!(!self.switching.load(Ordering::Acquire),"Workspace change in progress");
        ensure!(!entries.is_empty(), "No settings changed");
        let mut db = self.db.lock().unwrap();
        ensure!(
            self.revision(&db)? == revision,
            "Permissions changed. Refresh settings."
        );
        for entry in entries {
            if entry.rule.is_some() {
                let current = self.inspect(&entry.path)?;
                ensure!(
                    entry.object == current.object && entry.path == current.path,
                    "Resource changed"
                );
            } else {
                ensure!(
                    db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM rules WHERE subject=? AND object=?)",
                        params![self.subject, entry.object],
                        |row| row.get::<_, bool>(0)
                    )?,
                    "Unknown permission"
                );
            }
        }
        // A failed revocation must not silently reinstate the previous allow.
        // Keep this marker across a crash until the original save succeeds.
        let change = serde_json::to_string(entries)?;
        self.suspended.store(true, Ordering::Release);
        let exits = self.change_resources(entries);
        db.execute(
            "INSERT OR IGNORE INTO pending_changes VALUES(?,?)",
            params![self.subject, change],
        )?;
        let tx = db.transaction()?;
        ensure!(
            tx.execute(
                "DELETE FROM pending_changes WHERE subject=? AND entries=?",
                params![self.subject, change]
            )? == 1,
            "Retry the unfinished permission change first"
        );
        self.apply_rules(&tx,revision,entries)?;
        tx.commit()?;
        self.suspended.store(false, Ordering::Release);
        Ok((revision + 1, exits))
    }

    fn write_rules(&self,tx:&rusqlite::Transaction<'_>,entries:&[Entry])->Result<()> {
        for entry in entries {
            if let Some(rule) = entry.rule {
                tx.execute(
                    "INSERT OR REPLACE INTO rules VALUES(?,?,?,?)",
                    params![
                        self.subject,
                        entry.object,
                        entry.path.to_str().context("Invalid path")?,
                        serde_json::to_string(&rule)?
                    ],
                )?;
            } else {
                ensure!(
                    tx.execute(
                        "DELETE FROM rules WHERE subject=? AND object=?",
                        params![self.subject, entry.object]
                    )? == 1,
                    "Unknown permission"
                );
            }
        }
        tx.execute(
            "UPDATE subjects SET revision=revision+1 WHERE subject=?",
            [&self.subject],
        )?;
        for (id, scope) in self.grants(tx)? {
            if entries
                .iter()
                .any(|entry| scope.path.starts_with(&entry.path) || scope.object == entry.object)
            {
                tx.execute(
                    "DELETE FROM file_grants WHERE subject=?1 AND id=?2 AND NOT EXISTS (
                       SELECT 1 FROM grant_details WHERE subject=?1 AND id=?2 AND blocked=1)",
                    params![self.subject, id],
                )?;
            }
        }
        Ok(())
    }

    fn apply_rules(&self,tx:&rusqlite::Transaction<'_>,revision:i64,entries:&[Entry])->Result<()> {
        self.write_rules(tx, entries)?;
        self.refresh_requests(tx, revision + 1, |req| {
            entries.iter().any(|entry| {
                req.target.starts_with(&entry.path)
                    || req
                        .destination()
                        .is_some_and(|dest| dest.starts_with(&entry.path))
                    || req
                        .scope()
                        .is_some_and(|scope| scope.object == entry.object)
            })
        })?;
        Ok(())
    }

    fn refresh_requests(
        &self,
        tx: &Connection,
        revision: i64,
        affected: impl Fn(&Request) -> bool,
    ) -> Result<()> {
        self.refresh_decisions(tx, revision, None, affected)
    }

    fn refresh_decisions(
        &self, tx: &Connection, revision: i64, mode: Option<access::AccessMode>,
        affected: impl Fn(&Request) -> bool,
    ) -> Result<()> {
        // Retain the original step. A reply to its previous view can no longer win.
        // Never convert a still-open request to a submission on a settings save.
        // A mode change is published only after this transaction commits.
        let mode_revision = mode.unwrap_or_else(|| self.access_mode()).revision;
        for (mut req, approved) in self.outstanding(tx)? {
            if let Some(next) = mode {
                if req.impact() == Impact::ProtectedReplace || req.copy_number.is_some() {
                    req.mode_revision = Some(next.revision);
                } else if next.full {
                    // Keep the outstanding decision pending until its own reply arrives.
                    continue;
                }
            }
            req.revision = revision;
            let state = if approved && !affected(&req) {
                "approved"
            } else {
                "pending"
            };
            tx.execute(
                "UPDATE operations SET snapshot=?,state=?,target=COALESCE(?,target)
                 WHERE subject=? AND id=?",
                params![serde_json::to_string(&req)?, state, req.edit_review_key(mode_revision)?,
                    self.subject, req.id],
            )?;
        }
        Ok(())
    }

    fn grants(&self, db: &Connection) -> Result<Vec<(String, Scope)>> {
        let mut query =
            db.prepare("SELECT id,scope FROM file_grants WHERE subject=? ORDER BY rowid")?;
        let mut rows = query.query([&self.subject])?;
        let mut grants = vec![];
        while let Some(row) = rows.next()? {
            grants.push((
                row.get(0)?,
                serde_json::from_str(&row.get::<_, String>(1)?)?,
            ));
        }
        Ok(grants)
    }

    pub fn saved_grants(&self) -> Result<serde_json::Value> {
        let db = self.db.lock().unwrap();
        let mut query = db.prepare(
            "SELECT g.id,g.scope,COALESCE(d.blocked,0),d.last_used,d.last_task
            FROM file_grants g LEFT JOIN grant_details d USING(subject,id)
            WHERE g.subject=? AND g.task='' ORDER BY g.rowid",
        )?;
        let mut rows = query.query([&self.subject])?;
        let mut grants = Vec::new();
        while let Some(row) = rows.next()? {
            let scope: Scope = serde_json::from_str(&row.get::<_, String>(1)?)?;
            let available = self
                .inspect(&scope.path)
                .is_ok_and(|entry| entry.path == scope.path && entry.object == scope.object);
            let fallback = if available {
                match scope.policy(self, &db)? {
                    Decision::Allow => Some("allow"),
                    Decision::Deny => Some("deny"),
                    _ => Some("ask"),
                }
            } else {
                None
            };
            grants.push(serde_json::json!({"id":row.get::<_,String>(0)?,"path":scope.path,
                "operation":scope.operation,"blocked":row.get::<_,bool>(2)?,
                "available":available,"fallback":fallback,
                "lastUsed":row.get::<_,Option<i64>>(3)?,"lastTask":row.get::<_,Option<String>>(4)?}));
        }
        let mut operations = db.prepare(
            "SELECT id,tool,origin,saved,ceiling,label FROM operation_details JOIN operation_grants USING(subject,scope)
             WHERE subject=? ORDER BY operation_grants.rowid",
        )?;
        let operations = operations.query_map([&self.subject], |row| {
            Ok(serde_json::json!({
                "id": row.get::<_,String>(0)?, "tool": row.get::<_,Option<String>>(1)?,
                "origin": row.get::<_,Option<String>>(2)?, "saved": row.get::<_,Option<i64>>(3)?,
                "limit": row.get::<_,i64>(4)?, "label": row.get::<_,Option<String>>(5)?,
            }))
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(serde_json::json!({"revision":self.revision(&db)?,"grants":grants,"operations":operations}))
    }

    pub fn change_grant(&self, id: &str, revision: i64, blocked: Option<bool>) -> Result<access::PendingExits> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        self.ready()?;
        ensure!(self.revision(&tx)? == revision, "Permission changed");
        if id.starts_with("op:") {
            ensure!(blocked.is_none(), "Operation grants can only be revoked");
            let scope: Vec<u8> = tx.query_row(
                "SELECT scope FROM operation_details WHERE subject=? AND id=?",
                params![self.subject, id], |row| row.get(0),
            )?;
            tx.execute("DELETE FROM operation_grants WHERE subject=? AND scope=?", params![self.subject, scope])?;
            // Only this operation's in-memory decisions and pending approvals are stale.
            tx.execute("INSERT INTO revoked_operations VALUES(?,1)
                        ON CONFLICT(scope) DO UPDATE SET version=version+1", [&scope])?;
            tx.commit()?;
            return Ok(vec![]);
        }
        let scope: String = tx.query_row(
            "SELECT scope FROM file_grants WHERE subject=? AND id=? AND task=''",
            params![self.subject, id],
            |row| row.get(0),
        )?;
        let revoked: Scope = serde_json::from_str(&scope)?;
        let exits = if blocked != Some(false) {
            self.change_resources(&[Entry {path:revoked.path.clone(), object:revoked.object.clone(), rule:None}])
        } else { vec![] };
        if let Some(blocked) = blocked {
            if !blocked {
                ensure!(
                    self.inspect(&revoked.path)?.object == revoked.object,
                    "Resource changed"
                );
                ensure!(
                    revoked.policy(self, &tx)? != Decision::Deny,
                    "File access prohibited"
                );
            }
            tx.execute(
                "INSERT INTO grant_details(subject,id,blocked) VALUES(?,?,?)
                ON CONFLICT(subject,id) DO UPDATE SET blocked=excluded.blocked",
                params![self.subject, id, blocked],
            )?;
        }
        tx.execute(
            "DELETE FROM file_grants WHERE subject=? AND scope=? AND (task<>'' OR ?)",
            params![self.subject, scope, blocked.is_none()],
        )?;
        tx.execute(
            "UPDATE subjects SET revision=revision+1 WHERE subject=?",
            [&self.subject],
        )?;
        self.refresh_requests(&tx, revision + 1, |req| {
            req.scope().as_ref() == Some(&revoked)
        })?;
        tx.commit()?;
        Ok(exits)
    }

    fn rules(&self, db: &Connection, path: &Path) -> Result<Vec<Rule>> {
        self.check_path(path)?;
        let mut query = db.prepare("SELECT choice FROM rules WHERE subject=? AND object=?")?;
        let mut out = Vec::new();
        for part in path.ancestors() {
            if !part.try_exists()? {
                continue;
            }
            let object = identity(part)?;
            if let Some(root) = &self.dedicated {
                ensure!(object != root.object || (part == root.path && root.verified()),
                    "The registered dedicated directory moved");
            }
            if let Some(choice) = query
                .query_row(params![self.subject, object], |row| {
                    row.get::<_, String>(0)
                })
                .optional()?
            {
                out.push(serde_json::from_str(&choice)?);
            }
        }
        Ok(out)
    }

    pub(crate) fn read_filter(&self) -> Result<ReadFilter> {
        self.file_filter(false)
    }
    pub(crate) fn file_filter(&self, full: bool) -> Result<ReadFilter> {
        if full {
            self.ready()?;
            ensure!(self.access_mode().full, "Host file access revoked");
            return Ok(ReadFilter { changed: self.access.reads.subscribe(), profile: self.profile.clone(), dedicated: self.dedicated.clone(), restricted: Default::default() });
        }
        let (_, entries) = self.settings()?;
        self.ready()?;
        Ok(ReadFilter {
            changed: self.access.reads.subscribe(),
            profile: self.profile.clone(),
            dedicated: self.dedicated.clone(),
            restricted: entries
                .into_iter()
                .filter(|e| matches!(e.rule, Some(Rule::Ask | Rule::Deny | Rule::DenyEdit)))
                .map(|e| e.object)
                .collect(),
        })
    }

    fn operation_version(db: &Connection, scope: &[u8]) -> Result<i64> {
        Ok(db.query_row("SELECT version FROM revoked_operations WHERE scope=?", [scope], |r| r.get(0))
            .optional()?.unwrap_or_default())
    }

    pub(crate) fn operation_state(&self, scope: &[u8]) -> Result<(i64, u64)> {
        let db = self.db.lock().unwrap();
        self.ready()?;
        let limit = db.query_row(
            "SELECT ceiling FROM operation_grants WHERE subject=? AND scope=?",
            params![self.subject,scope], |row| row.get::<_,i64>(0),
        ).optional()?.unwrap_or_default();
        Ok((Self::operation_version(&db, scope)?, u64::try_from(limit)?))
    }

    pub(crate) fn save_operation(
        &self, scope: &[u8], version: i64, limit: u64, tool: &str, origin: Option<&str>, label: &str,
    ) -> Result<()> {
        let mut db = self.db.lock().unwrap();
        self.ready()?;
        let tx = db.transaction()?;
        ensure!(Self::operation_version(&tx, scope)? == version, "Operation permission changed");
        tx.execute(
            "INSERT INTO operation_grants VALUES(?,?,?)
             ON CONFLICT(subject,scope) DO UPDATE SET ceiling=max(ceiling,excluded.ceiling)",
            params![self.subject,scope,i64::try_from(limit)?],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO operation_details(subject,scope,id,tool,origin,saved,label)
             VALUES(?,?,'op:'||lower(hex(randomblob(16))),?,?,?,?)",
            params![self.subject,scope,tool,origin,i64::try_from(crate::subagent::ledger::now_ms())?,label],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn current_revision(&self) -> Result<i64> {
        let db = self.db.lock().unwrap();
        self.ready()?;
        self.revision(&db)
    }

    pub fn evaluate(&self, path: &Path, impact: Impact) -> Result<Option<Decision>> {
        self.evaluate_mode(path, impact, false)
    }

    pub(crate) fn evaluate_mode(&self, path: &Path, impact: Impact, full: bool) -> Result<Option<Decision>> {
        let db = self.db.lock().unwrap();
        self.ready()?;
        ensure!(!full || self.access_mode().full, "Access mode changed");
        self.file_policy(&db, path, impact, full)
    }

    fn file_policy(&self, db: &Connection, path: &Path, impact: Impact, full: bool) -> Result<Option<Decision>> {
        if full && impact != Impact::ProtectedReplace {
            self.check_path(path)?;
            return Ok(Some(Decision::Allow));
        }
        let rules = self.rules(db, path)?;
        Ok((!rules.is_empty()).then(|| decide(impact, false, &rules)))
    }

    // A shell can reach every descendant of the mounted root, regardless of
    // its initial working directory. A cached grant is not a policy override.
    pub(crate) fn check_sandbox(&self, root: &Path) -> Result<(i64, bool)> {
        let root = root.canonicalize()?;
        let db = self.db.lock().unwrap();
        let writable = self.check_mount(&db, &root)?;
        Ok((self.revision(&db)?, writable))
    }

    fn check_mount(&self, db: &Connection, root: &Path) -> Result<bool> {
        self.ready()?;
        let prohibited = |rule: &Rule| matches!(rule, Rule::Deny | Rule::DenyEdit);
        let conflict = "Sandbox overlaps a protected resource. Use a smaller workspace without prohibited files or folders.";
        let rules = self.rules(db, root)?;
        ensure!(!rules.iter().any(prohibited), conflict);
        let mut writable = decide(Impact::Create, true, &rules) == Decision::Allow;
        let mut query = db.prepare("SELECT path,choice,object FROM rules WHERE subject=?")?;
        let mut rows = query.query([&self.subject])?;
        let mut moved = std::collections::HashSet::new();
        while let Some(row) = rows.next()? {
            let rule: Rule = serde_json::from_str(&row.get::<_, String>(1)?)?;
            if rule == Rule::Edit { continue; }
            let path = PathBuf::from(row.get::<_, String>(0)?);
            if !prohibited(&rule) {
                // A command can modify the entire mount, including read-only descendants.
                if path.starts_with(root) { writable = false; }
                continue;
            }
            let object: String = row.get(2)?;
            if identity(&path).as_ref().ok() == Some(&object) {
                ensure!(!path.canonicalize()?.starts_with(root), conflict);
                if path.is_dir() { continue; }
                // A file can also have another hard link under the mount.
            }
            moved.insert(object);
        }
        // No path prefix can exclude a moved object. Resolve uncertain
        // identities inside the proposed mount without following links.
        if !moved.is_empty() {
            let mut dirs = vec![root.to_owned()];
            while let Some(dir) = dirs.pop() {
                for entry in std::fs::read_dir(dir)? {
                    let entry = entry?;
                    let kind = entry.file_type()?;
                    #[cfg(windows)]
                    {
                        use std::os::windows::fs::MetadataExt;
                        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
                        if entry.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 { continue; }
                    }
                    if !kind.is_dir() && !kind.is_file() { continue; }
                    let path = entry.path();
                    ensure!(!moved.contains(&identity(&path)?), conflict);
                    if kind.is_dir() { dirs.push(path); }
                }
            }
        }
        Ok(writable)
    }

    pub(super) fn ready(&self) -> Result<()> {
        ensure!(!self.access.revoking.load(Ordering::Acquire), "Access mode change incomplete. Retry saving standard access.");
        ensure!(!self.switching.load(Ordering::Acquire),"Workspace change in progress");
        ensure!(
            !self.suspended.load(Ordering::Acquire),
            "Permission change incomplete. Retry saving before continuing."
        );
        Ok(())
    }

    pub fn prepare(
        &self,
        task: &str,
        supervised: bool,
        route: Option<&str>,
        call_id: Option<String>,
        batch: Option<&str>,
        existing: Option<Existing>,
        workspace: &Path,
        target: &Path,
        expires: Option<u64>,
        arguments: serde_json::Value,
    ) -> Result<(Request, bool)> {
        ensure!(
            arguments
                .get("path")
                .and_then(|v| v.as_str())
                .map(Path::new)
                == Some(target)
                && (existing.is_some()
                    || (arguments["create_only"] == true && arguments["content"].is_string())),
            "Invalid file creation request"
        );
        let workspace = workspace.canonicalize()?;
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        self.ready()?;
        let directory = existing_directory(
            existing
                .as_ref()
                .and_then(|e| e.destination.as_deref())
                .unwrap_or(target),
        )?;
        let mut req = Request {
            supervised,
            mode_revision: None,
            sandbox_grant: Default::default(),
            task_access: None,
            project: None,
            copy_number: if existing.is_none() && target.try_exists()? { Some(2) } else { None },
            existing,
            id: uuid::Uuid::new_v4().to_string(),
            task: task.into(),
            route: route.map(str::to_owned),
            call_id,
            batch: batch.map(str::to_owned),
            revision: self.revision(&tx)?,
            root: identity(&workspace)?,
            workspace,
            target: target.into(),
            parent: identity(&directory)?,
            directory,
            expires,
            arguments,
        };
        req.verify()?;
        if req.impact() == Impact::ProtectedReplace || req.copy_number.is_some() {
            req.mode_revision = Some(self.access_mode().revision);
        }
        let decision = self.check_operation(&tx, &req)?;
        let ask = decision != Decision::Allow;
        let key = if let Some(key) = req.edit_review_key(self.access_mode().revision)? {
            key
        } else if req.existing.is_some() {
            serde_json::to_string(&(req.tool(), target, req.destination()))?
        } else {
            target.to_str().context("Invalid destination")?.to_owned()
        };
        if ask {
            req.prompt()?;
        }
        ensure!(
            tx.execute(
                "INSERT OR IGNORE INTO operations VALUES(?,?,?,?,?,?)",
                params![
                    self.subject,
                    req.id,
                    task,
                    key,
                    if ask { "pending" } else { "approved" },
                    serde_json::to_string(&req)?
                ]
            )? == 1,
            "This task already requested this destination. Check the original decision or receipt."
        );
        tx.commit()?;
        Ok((req, ask))
    }

    pub fn has_waiting(&self, task: &str) -> Result<bool> {
        Ok(self.db.lock().unwrap().query_row(
            "SELECT EXISTS(SELECT 1 FROM operations WHERE subject=? AND task=? AND state IN ('pending','approved'))",
            params![self.subject,task],|row|row.get(0))?)
    }

    pub fn waiting(&self) -> Result<Vec<(Request, bool)>> {
        self.outstanding(&self.db.lock().unwrap())
    }

    // A sibling copy can create previously missing intermediate folders.
    // Only an explicit resume can replace the pending snapshot. No decision
    // follows it, and the original ancestor, source and destination stay fixed.
    pub(crate) fn refresh_pending_copy(&self, req: &mut Request) -> Result<()> {
        let Some(destination) = req.destination() else { return Ok(()) };
        let current = existing_directory(destination)?;
        if current == req.directory { return Ok(()) }
        ensure!(current.starts_with(&req.directory) && current.starts_with(&req.workspace)
            && req.directory.canonicalize()? == req.directory && identity(&req.directory)? == req.parent,
            "Copy destination changed");
        let mut next = req.clone();
        next.id = uuid::Uuid::new_v4().to_string();
        next.parent = identity(&current)?;
        next.directory = current;
        next.verify()?;
        let db = self.db.lock().unwrap();
        self.ready()?;
        ensure!(self.revision(&db)? == next.revision, "Permission changed");
        self.check_operation(&db, &next)?;
        ensure!(db.execute(
            "UPDATE operations SET id=?,snapshot=? WHERE subject=? AND id=? AND state='pending' AND snapshot=?",
            params![next.id, serde_json::to_string(&next)?, self.subject, req.id, serde_json::to_string(req)?],
        )? == 1, "Copy request expired");
        *req = next;
        Ok(())
    }

    fn outstanding(&self, db: &Connection) -> Result<Vec<(Request, bool)>> {
        let mut query=db.prepare("SELECT snapshot,state FROM operations WHERE subject=? AND state IN ('pending','approved') ORDER BY rowid")?;
        let mut rows = query.query([&self.subject])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push((
                serde_json::from_str(&row.get::<_, String>(0)?)?,
                row.get::<_, String>(1)? == "approved",
            ));
        }
        Ok(out)
    }

    pub fn expire_confirmation(&self, req: &Request) -> Result<()> {
        ensure!(req.impact()==Impact::ProtectedReplace && self.db.lock().unwrap().execute(
            "UPDATE operations SET state='pending' WHERE subject=? AND id=? AND state='approved' AND snapshot=?",
            params![self.subject,req.id,serde_json::to_string(req)?])?==1,"Confirmation expired");
        Ok(())
    }

    #[cfg(test)]
    fn answer(&self, req: &Request, answer: Answer) -> Result<()> {
        self.answer_many(&[(req, answer)]).map(|_| ())
    }

    pub fn answer_many(&self, decisions: &[(&Request, Answer)]) -> Result<i64> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let (first, _) = decisions.first().context("No file decisions")?;
        let mut upgrades = Vec::new();
        for &(req, answer) in decisions {
            ensure!(
                req.task == first.task
                    && req.batch == first.batch
                    && req.revision == first.revision
                    && req.workspace == first.workspace,
                "File approval group changed"
            );
            if decisions.len() > 1 {
                ensure!(
                    first.same_review(req) && req.impact() != Impact::ProtectedReplace,
                    "Separate approval required"
                );
            }
            if decisions.len() > 1 || answer != Answer::Deny {
                req.verify()?;
            }
            self.record_answer(&tx, req, answer)?;
            if answer == Answer::UpgradeFolder {
                let mut entry = self.inspect(req.sandbox_root())?;
                ensure!(self.direct_rule(&tx, &entry)? == Some(Rule::Read), "Folder permission changed");
                entry.rule = Some(Rule::Edit);
                upgrades.push(entry);
            }
        }
        // Commit the folder and the reviewed steps together. Widening an existing read
        // grant preserves approved siblings without approving any still-pending step.
        let mut revision = first.revision;
        if !upgrades.is_empty() {
            self.write_rules(&tx, &upgrades)?;
            revision += 1;
            self.refresh_requests(&tx, revision, |_| false)?;
        }
        tx.commit()?;
        Ok(revision)
    }

    fn record_answer(&self, tx: &Connection, req: &Request, answer: Answer) -> Result<()> {
        let allow = answer != Answer::Deny;
        if allow {
            self.ready()?;
            self.check_operation(tx, req)?;
            ensure!(self.revision(tx)? == req.revision, "Permission changed");
        }
        let borrowed = req.sandbox_grant.get().is_some();
        ensure!(!borrowed || answer == Answer::Once, "Invalid shared decision");
        ensure!(
            tx.execute(
                "UPDATE operations SET state=?1,snapshot=CASE WHEN ?1!='denied' THEN snapshot END
            WHERE subject=?2 AND id=?3 AND state='pending' AND snapshot=?4",
                params![
                    if borrowed { "pending" } else if allow { "approved" } else { "denied" },
                    self.subject,
                    req.id,
                    serde_json::to_string(req)?
                ]
            )? == 1,
            "Decision expired"
        );
        // Never extend one exclusive creation to other names in the directory.
        if (req.supervised || !self.access_mode().full) && !borrowed && answer != Answer::UpgradeFolder && (answer == Answer::Always || (allow && req.existing.is_some())) {
            let scope = req.scope();
            ensure!(
                answer != Answer::Always || scope.is_some(),
                "Operation cannot be saved"
            );
            if let Some(scope) = scope {
                let task = if answer == Answer::Always {
                    ""
                } else {
                    &req.task
                };
                tx.execute("INSERT INTO file_grants VALUES(?,?,?,?) ON CONFLICT(subject,scope,task) DO NOTHING",
                    params![self.subject,req.id,serde_json::to_string(&scope)?,task])?;
            }
        }
        Ok(())
    }

    pub fn needs_review(&self, req: &Request) -> Result<bool> {
        let db = self.db.lock().unwrap();
        self.ready()?;
        ensure!(self.revision(&db)? == req.revision, "Permission changed");
        Ok(self.check_operation(&db, req)? != Decision::Allow)
    }

    fn check_operation(&self, db: &Connection, req: &Request) -> Result<Decision> {
        let mode = self.access_mode();
        ensure!(req.mode_revision.is_none_or(|v| v == mode.revision), "File confirmation expired");
        let full = mode.full && !req.supervised;
        let choice = self.file_policy(db, &req.target, req.impact(), full)?.unwrap_or(Decision::Ask);
        if full && req.impact() != Impact::ProtectedReplace {
            if let Some(destination) = req.destination() { self.check_path(destination)?; }
            return Ok(choice);
        }
        ensure!(choice != Decision::Deny, "File access prohibited");
        if let Some(path) = req.destination() {
            ensure!(
                decide(Impact::Create, true, &self.rules(db, path)?) != Decision::Deny,
                "Copy destination prohibited"
            );
            return Ok(Decision::Ask);
        }
        if req.route.is_none() {
            return Ok(Decision::Ask);
        }
        if let Some(scope) = req.scope() {
            let blocked = db.query_row(
                "SELECT MAX(COALESCE(d.blocked,0)) FROM file_grants g
                LEFT JOIN grant_details d USING(subject,id)
                WHERE g.subject=? AND g.scope=? AND g.task IN ('',?)",
                params![self.subject, serde_json::to_string(&scope)?, req.task],
                |row| row.get::<_, Option<bool>>(0),
            )?;
            ensure!(blocked != Some(true), "File operation prohibited");
            if blocked == Some(false) && choice == Decision::Ask {
                return Ok(Decision::Allow);
            }
        }
        Ok(choice)
    }

    pub fn claim(&self, req: &Request) -> Result<()> {
        ensure!(req.copy_number.is_none(), "Choose a new copy or cancel delivery");
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        self.ready()?;
        req.verify()?;
        ensure!(
            self.revision(&tx)? == req.revision
                && self.check_operation(&tx, req)? != Decision::Deny,
            "Permission changed"
        );
        let expected = if req.sandbox_grant.get().is_some() { "pending" } else { "approved" };
        ensure!(tx.execute("UPDATE operations SET state='attempt',snapshot=NULL WHERE subject=? AND id=? AND state=? AND snapshot=?",
            params![self.subject,req.id,expected,serde_json::to_string(req)?])?==1,"Approval expired or consumed");
        tx.commit()?;
        Ok(())
    }

    pub fn fail_unclaimed(&self, req: &Request) -> Result<()> {
        self.db.lock().unwrap().execute(
            "UPDATE operations SET state='failed',snapshot=NULL
             WHERE subject=? AND id=? AND state=? AND snapshot=?",
            params![self.subject, req.id, if req.sandbox_grant.get().is_some() {"pending"} else {"approved"}, serde_json::to_string(req)?],
        )?;
        Ok(())
    }

    pub fn finish(&self, req: &Request, created: bool) -> Result<()> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        ensure!(
            tx.execute(
                "UPDATE operations SET state=? WHERE subject=? AND id=? AND state='attempt'",
                params![
                    if created && req.existing.is_none() {
                        "created"
                    } else if created {
                        "done"
                    } else {
                        "failed"
                    },
                    self.subject,
                    req.id
                ]
            )? == 1,
            "Unknown attempt"
        );
        if created {
            if let Some(scope) = req.scope() {
                tx.execute("INSERT INTO grant_details(subject,id,last_used,last_task)
                    SELECT subject,id,?,? FROM file_grants WHERE subject=? AND scope=? AND task=''
                    ON CONFLICT(subject,id) DO UPDATE SET last_used=excluded.last_used,last_task=excluded.last_task",
                    params![i64::try_from(crate::subagent::ledger::now_ms())?,req.task,self.subject,serde_json::to_string(&scope)?])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn cancel(&self, task: &str) -> Result<()> {
        let db = self.db.lock().unwrap();
        db.execute(
            "DELETE FROM file_grants WHERE subject=? AND task=?",
            params![self.subject, task],
        )?;
        db.execute("UPDATE operations SET state='cancelled',snapshot=NULL WHERE subject=? AND task=? AND state IN ('pending','approved')",
            params![self.subject,task])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    struct Fixture {
        root: PathBuf,
        file: PathBuf,
        workspace: PathBuf,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.root).unwrap();
        }
    }
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            let profile = root.join("profile");
            fs::create_dir_all(&profile).unwrap();
            let workspace = root.join("workspace");
            fs::create_dir(&workspace).unwrap();
            Self {
                workspace: workspace.canonicalize().unwrap(),
                file: profile.join("client"),
                root,
            }
        }
        fn open(&self) -> Store {
            Store::open(&self.file, "a".repeat(64)).unwrap()
        }
        fn prepare(&self, store: &Store, task: &str) -> Result<(Request, bool)> {
            let target = self.workspace.join("result");
            store.prepare(
                task,
                false,
                Some("route"),
                None,
                None,
                None,
                &self.workspace,
                &target,
                None,
                json!({"path":target,"content":"frozen","create_only":true}),
            )
        }
    }
    #[test]
    fn folder_rules_control_both_sandbox_and_files_and_delete_restores_inheritance() -> Result<()> {
        let fx = Fixture::new();
        let store = fx.open();
        let child = fx.workspace.join("child");
        fs::create_dir(&child)?;
        let file = child.join("output");
        let mut parent = store.inspect(&fx.workspace)?;
        parent.rule = Some(Rule::Edit);
        store.save(0, &[parent])?;
        assert_eq!(store.check_sandbox(&child)?, (1, true));
        let mut entry = store.inspect(&child)?;
        entry.rule = Some(Rule::Read);
        store.save(1, &[entry.clone()])?;
        assert_eq!(store.evaluate(&file, Impact::Read)?, Some(Decision::Allow));
        assert_eq!(store.evaluate(&file, Impact::Create)?, Some(Decision::Ask));
        assert_eq!(store.check_sandbox(&child)?, (2, false));
        assert_eq!(store.check_sandbox(&fx.workspace)?, (2, false));
        entry.rule = Some(Rule::Deny);
        store.save(2, &[entry.clone()])?;
        assert!(store.check_sandbox(&child).is_err());
        assert_eq!(store.evaluate(&file, Impact::Read)?, Some(Decision::Deny));
        entry.rule = None;
        store.save(3, &[entry])?;
        drop(store);
        let reopened = fx.open();
        assert_eq!(reopened.settings()?.1.len(), 1);
        assert_eq!(reopened.resource(&child)?["entry"]["rule"], serde_json::Value::Null);
        assert_eq!(reopened.check_sandbox(&child)?, (4, true));
        assert_eq!(reopened.evaluate(&file, Impact::Create)?, Some(Decision::Allow));
        Ok(())
    }

    #[test]
    fn mode_mount_includes_ancestors_and_descendants_not_siblings() -> Result<()> {
        for rule in [Rule::DenyEdit, Rule::Deny] {
            let fx = Fixture::new();
            let store = fx.open();
            let branch = fx.workspace.join("branch");
            let nested = branch.join("inside");
            let sibling = fx.workspace.join("branch-other");
            fs::create_dir_all(&nested)?;
            fs::create_dir(&sibling)?;
            let mut entry = store.inspect(&branch)?;
            entry.rule = Some(rule);
            store.save(0, &[entry.clone()])?;
            assert!(store.check_sandbox(&fx.workspace).is_err());
            assert!(store.check_sandbox(&branch).is_err());
            assert!(store.check_sandbox(&nested).is_err());
            store.check_sandbox(&sibling)?;
            entry.rule = Some(Rule::Edit);
            store.save(1, &[entry])?;
            store.check_sandbox(&fx.workspace)?;
        }
        Ok(())
    }

    #[test]
    fn review_moved_resource_follows_identity_and_releases_old_location() -> Result<()> {
        let fx = Fixture::new();
        let store = fx.open();
        let before = fx.workspace.join("one");
        let after = fx.workspace.join("two");
        fs::create_dir_all(before.join("limited"))?;
        fs::create_dir(&after)?;
        let mut rule = store.inspect(&before.join("limited"))?;
        rule.rule = Some(Rule::Deny);
        store.save(0, &[rule])?;
        fs::rename(before.join("limited"),after.join("renamed"))?;
        fs::create_dir(before.join("limited"))?;
        assert_eq!(store.evaluate(&after.join("renamed"),Impact::Read)?,Some(Decision::Deny));
        assert!(store.check_sandbox(&after).is_err());
        store.check_sandbox(&before)?;
        Ok(())
    }

    #[tokio::test]
    async fn review_revocation_targets_running_mounts_and_shared_grants() -> Result<()> {
        let fx = Fixture::new();
        let store = fx.open();
        let other = fx.workspace.join("other");
        let limited = fx.workspace.join("limited");
        fs::create_dir(&limited)?;
        fs::create_dir(&other)?;
        let affected = store.sandbox_run(&fx.workspace,0,None)?;
        let mut unaffected = Some(store.sandbox_run(&other,0,Some("shared".to_owned()))?);
        let mut rule = store.inspect(&limited)?;
        rule.rule = Some(Rule::DenyEdit);
        store.save(0,&[rule])?;
        assert!(affected.check().is_err());
        affected.finish(true);
        unaffected.as_ref().unwrap().check()?;
        assert!(store.sandbox_run(&other,0,None).is_err());
        assert!(store.sandbox_run(&fx.workspace,1,None).is_err());
        let (result,()) = tokio::join!(store.revoke_sandbox("shared"),async {
            access::HostRun::revoked(&mut unaffected).await;
            unaffected.take().unwrap().finish(false);
        });
        assert_eq!(result["stopped"],0);
        assert_eq!(result["unconfirmed"],1);
        Ok(())
    }

    #[tokio::test]
    async fn review_unwritable_revocation_marker_does_not_restore_full() -> Result<()> {
        let fx = Fixture::new();
        let store = fx.open();
        store.change_access_mode(0,true).await?;
        let marker = fx.root.join("profile/permissions").join(format!("{}.restore-standard",store.subject()));
        fs::create_dir(&marker)?;
        assert!(store.change_access_mode(1,false).await.is_err());
        drop(store);
        fs::remove_dir(&marker)?;
        let next = fx.open();
        assert!(!next.access_mode().full);
        Ok(())
    }

    #[tokio::test]
    async fn mode_recovery_after_failed_downgrade_stays_restricted() -> Result<()> {
        let fx = Fixture::new();
        let store = fx.open();
        store.change_access_mode(0,true).await?;
        store.db.lock().unwrap().execute_batch(
            "CREATE TEMP TRIGGER fail_change BEFORE INSERT ON access_modes BEGIN SELECT RAISE(ABORT,'storage fault'); END;")?;
        assert!(store.change_access_mode(1,false).await.is_err());
        assert!(store.host_run(store.access_mode()).is_err());
        drop(store);
        let restored = fx.open();
        assert!(!restored.access_mode().full);
        assert!(restored.host_run(restored.access_mode()).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn ordinary_file_refusal_follows_access_not_the_editor() -> Result<()> {
        check_file_refusal(async |_, _| Ok(())).await
    }

    #[tokio::test]
    async fn resumed_file_refusal_after_unrelated_rule_change() -> Result<()> {
        check_file_refusal(async |store, pending| {
            let other = pending.workspace.join("another-folder");
            fs::create_dir(&other)?;
            let mut entry = store.inspect(&other)?;
            entry.rule = Some(Rule::Read);
            store.save(pending.revision, &[entry])?;
            assert!(store.answer(pending, Answer::Deny).is_err());
            Ok(())
        }).await
    }

    #[tokio::test]
    async fn resumed_file_refusal_after_returning_to_standard_access() -> Result<()> {
        check_file_refusal(async |store, pending| {
            store.change_access_mode(store.access_mode().revision, true).await?;
            store.change_access_mode(store.access_mode().revision, false).await?;
            assert!(store.answer(pending, Answer::Deny).is_err());
            Ok(())
        }).await
    }

    async fn check_file_refusal(refresh: impl std::ops::AsyncFnOnce(&Store, &Request) -> Result<()>) -> Result<()> {
        let fx = Fixture::new();
        let store = fx.open();
        let path = fx.workspace.join("report");
        fs::write(&path, "original")?;
        let mut folder = store.inspect(&fx.workspace)?;
        folder.rule = Some(Rule::Edit);
        let mut item = store.inspect(&path)?;
        item.rule = Some(Rule::Read);
        store.save(0, &[folder, item])?;
        let info = Existing::capture("portal_file_write", &path, None, Impact::Modify)?;
        let (req, ask) = store.prepare("task", false, Some("route"), None, None, Some(info),
            &fx.workspace, &path, None, json!({"path":path}))?;
        assert!(ask && !req.shareable(&store)?);
        refresh(&store, &req).await?;
        let (resumed, approved) = store.waiting()?.remove(0);
        assert!(!approved && resumed.id == req.id);
        assert_eq!(resumed.revision, store.current_revision()?);
        store.answer(&resumed, Answer::Deny)?;
        drop(store);
        let store = fx.open();
        let prepare = |task, tool, impact| {
            let info = Existing::capture(tool, &path, None, impact)?;
            store.prepare(task, false, Some("route"), None, None, Some(info),
                &fx.workspace, &path, None, json!({"path":path, "append":impact == Impact::Append}))
        };
        if let Ok((_, ask)) = prepare("task", "portal_file_edit", Impact::Modify) {
            panic!("repeat edit accepted after denial, ask={ask}");
        }
        assert!(!store.has_waiting("task")?);
        assert!(prepare("task", "portal_file_write", Impact::Append).is_err());
        assert!(prepare("other", "portal_file_edit", Impact::Modify)?.1);
        assert!(!prepare("task", "portal_file_read", Impact::Read)?.1);
        assert!(prepare("task", "portal_file_edit", Impact::ProtectedReplace)?.1);
        assert_eq!(fs::read_to_string(path)?, "original");
        Ok(())
    }

    #[test]
    fn ordinary_edits_use_directory_rules_and_preserve_legacy_snapshots() -> Result<()> {
        let fx = Fixture::new();
        let store = fx.open();
        let mut folder = store.inspect(&fx.workspace)?;
        folder.rule = Some(Rule::Edit);
        store.save(0, &[folder])?;
        let path = fx.workspace.join("report");
        fs::write(&path, "before")?;
        for (tool, batch) in [("portal_file_write", None), ("portal_file_edit", Some("batch"))] {
            let info = Existing::capture(tool, &path, None, Impact::Modify)?;
            let (req, ask) = store.prepare("task", false, Some("route"), None, batch, Some(info),
                &fx.workspace, &path, None, json!({"path":path}))?;
            assert!(!ask && req.impact() == Impact::Modify);
            let saved = serde_json::to_string(&req)?;
            let restored: Request = serde_json::from_str(&saved)?;
            assert!(restored.impact() == Impact::Modify);
            fs::write(&path, format!("updated by another writer using {tool}"))?;
            assert!(store.claim(&restored).is_err());
            store.fail_unclaimed(&restored)?;

            // The ledger compares the serialized snapshot byte for byte when claiming an old request.
            let legacy = saved.replace("\"ordinary_edit\":true,", "");
            let previous: Request = serde_json::from_str(&legacy)?;
            assert!(previous.impact() == Impact::ProtectedReplace);
            assert_eq!(serde_json::to_string(&previous)?, legacy);
        }
        Ok(())
    }

    #[tokio::test]
    async fn mode_change_expires_existing_overwrite() -> Result<()> {
        let fx = Fixture::new();
        let store = fx.open();
        let path = fx.workspace.join("document");
        fs::write(&path,"a")?;
        let (req,ask) = store.prepare("task",false,Some("route"),None,None,
            Some(Existing::capture("portal_file_edit",&path,None,Impact::ProtectedReplace)?),&fx.workspace,&path,None,json!({"path":path}))?;
        assert!(ask);
        store.change_access_mode(0,true).await?;
        assert!(store.answer(&req,Answer::Once).is_err());
        let (fresh,approved) = store.waiting()?.pop().unwrap();
        assert!(!approved && store.needs_review(&fresh)?);
        store.answer(&fresh,Answer::Once)?;
        store.change_access_mode(1,false).await?;
        assert!(store.claim(&fresh).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn mode_batch_and_single_obey_same_replacement_denials() -> Result<()> {
        for rule in [Rule::Deny, Rule::DenyEdit] {
            let fx = Fixture::new();
            let store = fx.open();
            let mut parent = store.inspect(&fx.workspace)?;
            parent.rule = Some(rule);
            store.save(0,&[parent])?;
            let path = fx.workspace.join("existing");
            fs::write(&path,"a")?;
            store.change_access_mode(0,true).await?;
            assert_eq!(store.evaluate(&path,Impact::ProtectedReplace)?,Some(Decision::Deny));
            for batch in [None,Some("batch")] {
                assert!(store.prepare("task",false,Some("route"),None,batch,
                    Some(Existing::capture("portal_file_edit",&path,None,Impact::ProtectedReplace)?),&fx.workspace,&path,None,json!({"path":path})).is_err());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn executor_supervision_survives_full_access_and_restart() -> Result<()> {
        let fx = Fixture::new();
        let store = fx.open();
        store.change_access_mode(0, true).await?;
        let target = fx.workspace.join("report");
        let (req, ask) = store.prepare(
            "restricted", true, Some("route"), None, None, None,
            &fx.workspace, &target, None,
            json!({"path":target,"content":"report","create_only":true}),
        )?;
        assert!(ask);
        assert!(store.claim(&req).is_err());
        drop(store);
        let store = fx.open();
        let (restored, approved) = store.waiting()?.pop().unwrap();
        assert!(restored.supervised && !approved);
        assert!(store.needs_review(&restored)?);
        assert!(!fx.prepare(&store, "inherited")?.1);
        Ok(())
    }

    #[tokio::test]
    async fn access_mode_is_persistent_subject_bound_and_never_creates_file_grants() -> Result<()> {
        let fx = Fixture::new();
        let store = fx.open();
        assert!(!store.access_mode().full);
        let mut rule = store.inspect(&fx.workspace)?;
        rule.rule = Some(Rule::Deny);
        store.save(0, &[rule])?;
        assert_eq!(store.evaluate(&fx.workspace, Impact::Read)?, Some(Decision::Deny));
        store.change_access_mode(0, true).await?;
        assert!(store.change_access_mode(0, false).await.is_err());
        let (req, ask) = fx.prepare(&store, "task")?;
        assert!(!ask);
        assert!(store.saved_grants()?["grants"].as_array().unwrap().is_empty());
        drop(store);
        let other = Store::open(&fx.file, "b".repeat(64))?;
        assert!(!other.access_mode().full);
        drop(other);
        let store = fx.open();
        assert!(store.access_mode().full);
        store.change_access_mode(1, false).await?;
        assert!(store.claim(&req).is_err());
        assert!(store.needs_review(&req).is_err());
        assert_eq!(store.evaluate(&fx.workspace, Impact::Read)?, Some(Decision::Deny));
        assert!(!store.waiting()?[0].1);
        Ok(())
    }

    #[tokio::test]
    async fn access_mode_revokes_each_host_run_and_reports_only_verified_exits() -> Result<()> {
        let fx = Fixture::new();
        let store = fx.open();
        store.change_access_mode(0, true).await?;
        let old = store.access_mode();
        let mut running = Some(store.host_run(old)?);
        let mut uncertain = Some(store.host_run(old)?);
        let (updated, ()) = tokio::join!(store.change_access_mode(1, false), async {
            access::HostRun::revoked(&mut running).await;
            assert!(running.as_ref().unwrap().check().is_err());
            running.take().unwrap().finish(true);
            uncertain.take().unwrap().finish(false);
        });
        let updated = updated?;
        assert_eq!(updated["stopped"], 1);
        assert_eq!(updated["unconfirmed"], 1);
        store.change_access_mode(2, true).await?;
        assert!(store.host_run(old).is_err());
        Ok(())
    }

    #[test]
    fn recovered_copies_share_a_review_but_keep_their_own_decisions() {
        let fx = Fixture::new();
        let store = fx.open();
        let prepare = |name: &str, task: &str| {
            let source = fx.workspace.join(name.replace('/', "-"));
            let target = fx.workspace.join(format!("output-{name}"));
            fs::write(&source, name).unwrap();
            let existing = Existing::capture("portal_file_copy", &source, Some(target.clone()), Impact::Read).unwrap();
            store.prepare(task, false, Some("route"), Some(name.to_owned()), None, Some(existing), &fx.workspace,
                &source, None, json!({"path":source,"destination":target})).unwrap().0
        };
        let a = prepare("first", "task");
        let b = prepare("second", "task");
        let other = prepare("third", "another");
        let staged = prepare("stage/input", "task");
        assert!(staged.same_review(&staged));
        assert!(!a.same_review(&staged));
        assert!(a.same_review(&b));
        assert!(!a.same_review(&other));
        assert!(store.answer_many(&[(&a, Answer::Once), (&other, Answer::Once)]).is_err());
        store.answer_many(&[(&a, Answer::Once), (&b, Answer::Deny)]).unwrap();
        store.claim(&a).unwrap();
        assert!(store.claim(&b).is_err());
        assert!(store.claim(&other).is_err());
        assert!(!fx.workspace.join("output-second").exists());
    }

    #[test]
    fn sibling_copy_requires_a_new_decision_after_parent_creation() {
        let fx = Fixture::new();
        let store = fx.open();
        let source = fx.workspace.join("source");
        fs::write(&source, "original").unwrap();
        let parent = fx.workspace.join("stage");
        let target = parent.join("result");
        let existing = Existing::capture("portal_file_copy", &source, Some(target.clone()), Impact::Read).unwrap();
        let (original, ask) = store.prepare("task", false, Some("route"), None, None, Some(existing),
            &fx.workspace, &source, None, json!({"path":source,"destination":target})).unwrap();
        assert!(ask);
        fs::create_dir(&parent).unwrap();
        assert!(store.answer_many(&[(&original, Answer::Once)]).is_err());
        let mut current = original.clone();
        store.refresh_pending_copy(&mut current).unwrap();
        assert_ne!(current.id, original.id);
        assert_eq!(current.directory, parent);
        assert!(store.answer_many(&[(&original, Answer::Deny)]).is_err());
        assert!(store.needs_review(&current).unwrap());
        fs::write(&target, "other").unwrap();
        assert!(store.answer_many(&[(&current, Answer::Once)]).is_err());
        assert_eq!(fs::read_to_string(target).unwrap(), "other");
    }

    #[test]
    fn collisions_require_the_current_decision_and_the_original_directory() {
        let fx = Fixture::new();
        let store = fx.open();
        let path = fx.workspace.join("result");
        fs::write(&path, "original").unwrap();
        let (req, ask) = fx.prepare(&store, "first").unwrap();
        assert!(ask);
        let number = req.copy_number.unwrap();
        assert!(store.decide_copy(&req, number, true).is_err());
        store.answer(&req, Answer::Once).unwrap();
        assert!(store.claim(&req).is_err());
        let mut root = store.inspect(&fx.workspace).unwrap();
        root.rule = Some(Rule::DenyEdit);
        store.save(req.revision, &[root]).unwrap();
        assert!(store.decide_copy(&req, number, true).is_err());
        assert!(fx.prepare(&store, "blocked").is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "original");
        assert!(!req.proposed_copy().unwrap().exists());
    }

    #[test]
    fn late_collision_requires_a_new_choice_and_never_retargets_a_directory() {
        let fx = Fixture::new();
        let store = fx.open();
        let (req, _) = fx.prepare(&store, "late").unwrap();
        store.answer(&req, Answer::Once).unwrap();
        fs::write(&req.target, "competitor").unwrap();
        assert!(store.defer_collision(&req).unwrap());
        let (pending, approved) = store.waiting().unwrap().pop().unwrap();
        assert!(approved);
        assert!(store.claim(&req).is_err());
        let number = pending.copy_number.unwrap();
        fs::rename(&fx.workspace, fx.root.join("previous")).unwrap();
        fs::create_dir(&fx.workspace).unwrap();
        assert!(store.decide_copy(&pending, number, true).is_err());
        assert!(fs::read_dir(&fx.workspace).unwrap().next().is_none());
    }

    #[test]
    fn batch_rechecks_each_target_and_rolls_back_all_decisions() {
        let fx = Fixture::new();
        let store = fx.open();
        let prepare = |name: &str| {
            let target = fx.workspace.join(name);
            store
                .prepare(
                    "task",
                    false,
                    Some("route"),
                    Some(name.to_owned()),
                    Some("batch"),
                    None,
                    &fx.workspace,
                    &target,
                    None,
                    json!({"path":target,"content":"ok","create_only":true}),
                )
                .unwrap()
                .0
        };
        let first = prepare("first");
        let second = prepare("second");
        let last = prepare("last");
        let decisions = [
            (&first, Answer::Always),
            (&second, Answer::Deny),
            (&last, Answer::Always),
        ];
        fs::write(&last.target, "another writer").unwrap();
        assert!(store.answer_many(&decisions).is_err());
        assert!(store
            .waiting()
            .unwrap()
            .iter()
            .all(|(_, approved)| !approved));
        assert_eq!(store.saved_grants().unwrap()["grants"], json!([]));
        fs::remove_file(&last.target).unwrap();
        store.answer_many(&decisions).unwrap();
        assert_eq!(
            store.saved_grants().unwrap()["grants"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(store.answer_many(&decisions).is_err());
        assert!(store.claim(&second).is_err());
        store.claim(&first).unwrap();
        store.claim(&last).unwrap();
    }
    #[test]
    fn legacy_operations_remain_individually_revocable_after_upgrade() -> Result<()> {
        let fx = Fixture::new();
        let store = fx.open();
        // Reopen a pre-label database with both digest-only and previously listed grants.
        {
            let db = store.db.lock().unwrap();
            db.execute("ALTER TABLE operation_details DROP COLUMN label", [])?;
            for scope in [[1u8; 32], [2u8; 32]] {
                db.execute("INSERT INTO operation_grants VALUES(?,?,?)", params![store.subject, &scope[..], 10])?;
            }
            db.execute("INSERT INTO operation_details(subject,scope,id,tool) VALUES(?,?,?,?)",
                params![store.subject, &[2u8; 32][..], "op:previous", "example"])?;
        }
        drop(store);
        let store = fx.open();
        let listed = store.saved_grants()?;
        let legacy = &listed["operations"][0];
        assert!(legacy["tool"].is_null());
        let previous = &listed["operations"][1];
        assert_eq!(previous["tool"], "example");
        assert!(previous["label"].is_null());
        let id = legacy["id"].as_str().unwrap();
        drop(store);
        let store = fx.open();
        assert_eq!(store.saved_grants()?["operations"][0]["id"], id);
        store.change_grant(id, store.current_revision()?, None)?;
        assert_eq!(store.saved_grants()?["operations"], json!([previous]));
        store.change_grant("op:previous", store.current_revision()?, None)?;
        assert_eq!(store.saved_grants()?["operations"], json!([]));
        Ok(())
    }

    #[test]
    fn grant_is_atomic_scoped_deduplicated_and_revocable_across_restart() {
        let fx = Fixture::new();
        let store = fx.open();
        let (a, _) = fx.prepare(&store, "a").unwrap();
        let (b, _) = fx.prepare(&store, "b").unwrap();
        store.db.lock().unwrap().execute_batch("CREATE TEMP TRIGGER fail_grant BEFORE INSERT ON file_grants BEGIN SELECT RAISE(ABORT,'disk failure'); END;").unwrap();
        assert!(store.answer(&a, Answer::Always).is_err());
        assert!(store.waiting().unwrap().iter().all(|(_, ok)| !ok));
        store
            .db
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_grant")
            .unwrap();
        store.answer(&a, Answer::Always).unwrap();
        store.answer(&b, Answer::Always).unwrap();
        assert!(store.answer(&a, Answer::Always).is_err());
        store.cancel("a").unwrap();
        store.cancel("b").unwrap();
        drop(store);
        let other = Store::open(&fx.file, "b".repeat(64)).unwrap();
        assert!(fx.prepare(&other, "new").unwrap().1);
        drop(other);
        let store = fx.open();
        let saved = store.saved_grants().unwrap();
        assert_eq!(saved["grants"].as_array().unwrap().len(), 1);
        let (queued, ask) = fx.prepare(&store, "queued").unwrap();
        assert!(!ask);
        for (task, route, name) in [
            ("another", Some("route"), "different"),
            ("switch", Some("other"), "different"),
            ("hidden", None, "protected"),
            ("nested", Some("route"), "sub/nested"),
        ] {
            let target = fx.workspace.join(name);
            let (_, asked) = store
                .prepare(
                    task,
                    false,
                    route,
                    None,
                    None,
                    None,
                    &fx.workspace,
                    &target,
                    None,
                    json!({"path":target,"create_only":true,"content":"file"}),
                )
                .unwrap();
            assert_eq!(asked, task != "another");
        }
        assert!(store.change_grant(&a.id, 1, None).is_err());
        store.change_grant(&a.id, 0, None).unwrap();
        assert!(store.claim(&queued).is_err());
        assert!(store.waiting().unwrap().iter().all(|(_, ok)| !ok));
        assert!(fx.prepare(&store, "after").unwrap().1);
        assert!(store.saved_grants().unwrap()["grants"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn directory_review_is_independent_of_file_body_size() -> Result<()> {
        let fx = Fixture::new();
        let store = fx.open();
        let target = fx.workspace.join("output");
        let body = "x".repeat(crate::tools::APPROVAL_LIMIT + 1);
        let (req, ask) = store.prepare("write", false, Some("route"), None, None, None,
            &fx.workspace, &target, None,
            json!({"path":target,"content":body,"create_only":true}))?;
        assert!(ask && req.shareable(&store)?);
        let card: serde_json::Value = serde_json::from_str(&req.prompt()?)?;
        assert_eq!(card["arguments"]["path"], json!(target));
        assert!(card["arguments"].get("content").is_none());
        assert_eq!(store.waiting()?.pop().unwrap().0.arguments["content"], body);
        Ok(())
    }

    #[test]
    fn borrowed_access_never_becomes_a_durable_or_task_local_decision() {
        let fx = Fixture::new();
        let store = fx.open();
        let (req, ask) = fx.prepare(&store, "borrower").unwrap();
        assert!(ask && req.shareable(&store).unwrap());
        req.sandbox_grant.set(("room".into(), uuid::Uuid::new_v4().to_string())).unwrap();
        store.answer(&req, Answer::Once).unwrap();
        let (restored, approved) = store.waiting().unwrap().pop().unwrap();
        assert!(!approved && restored.sandbox_grant.get().is_none());
        assert!(store.claim(&restored).is_err());
        store.claim(&req).unwrap();
        store.finish(&req, true).unwrap();
        assert!(store.answer(&req, Answer::Once).is_err());
        assert!(fx.prepare(&store, "other").unwrap().1);
        assert_eq!(store.saved_grants().unwrap()["grants"], json!([]));
    }

    #[tokio::test]
    async fn saved_reads_follow_the_original_object_and_never_confirm_replacement() {
        let fx = Fixture::new();
        let store = fx.open();
        let target = fx.workspace.join("input");
        fs::write(&target, "first").unwrap();
        let request = |task: &str, tool: &str| {
            store
                .prepare(
                    task,
                    false,
                    Some("route"),
                    None,
                    None,
                    Some(Existing::capture(tool, &target, None, if tool == "portal_file_read" { Impact::Read } else { Impact::Modify }).unwrap()),
                    &fx.workspace,
                    &target,
                    None,
                    json!({"path":target}),
                )
                .unwrap()
        };
        let (one, _) = request("first", "portal_file_read");
        let (edit, _) = request("writer", "portal_file_edit");
        fs::write(&target, "updated content").unwrap();
        assert!(edit.verify().is_err());
        one.verify().unwrap();
        store.answer(&one, Answer::Once).unwrap();
        store.claim(&one).unwrap();
        store.finish(&one, true).unwrap();
        assert!(!request("first", "portal_file_read").1);
        assert_eq!(store.saved_grants().unwrap()["grants"], json!([]));
        store.change_access_mode(0, true).await.unwrap();
        store.change_access_mode(1, false).await.unwrap();
        let mut next_read = one.clone();
        next_read.mode_revision = Some(store.access_mode().revision);
        assert_eq!(store.check_operation(&store.db.lock().unwrap(), &next_read).unwrap(), Decision::Ask);
        let (two, ask) = request("second", "portal_file_read");
        assert!(ask);
        store.answer(&two, Answer::Always).unwrap();
        assert!(!request("next", "portal_file_read").1);
        let (replace, ask) = request("next", "portal_file_edit");
        assert!(ask);
        assert!(store.answer(&replace, Answer::Always).is_err());
        assert!(store.claim(&replace).is_err());
        fs::rename(&target, fx.workspace.join("previous")).unwrap();
        fs::write(&target, "second").unwrap();
        assert!(one.verify().is_err());
        assert!(request("after", "portal_file_read").1);
        assert_eq!(
            store.saved_grants().unwrap()["grants"][0]["available"],
            false
        );
        let revision = store.current_revision().unwrap();
        store.change_grant(&two.id, revision, Some(true)).unwrap();
        assert!(store.change_grant(&two.id, revision + 1, Some(false)).is_err());
        store.change_grant(&two.id, revision + 1, None).unwrap();
    }

    #[test]
    fn scoped_block_survives_restart_and_directory_allow_and_only_success_updates_usage() {
        let fx = Fixture::new();
        let store = fx.open();
        let (first, _) = fx.prepare(&store, "worker").unwrap();
        store.answer(&first, Answer::Always).unwrap();
        assert!(store.saved_grants().unwrap()["grants"][0]["lastUsed"].is_null());
        store.claim(&first).unwrap();
        store.finish(&first, false).unwrap();
        assert!(store.saved_grants().unwrap()["grants"][0]["lastUsed"].is_null());
        let (used, ask) = fx.prepare(&store, "writer").unwrap();
        assert!(!ask);
        store.claim(&used).unwrap();
        store.finish(&used, true).unwrap();
        let grant = &store.saved_grants().unwrap()["grants"][0];
        assert_eq!(grant["lastTask"], "writer");
        assert!(grant["lastUsed"].is_u64());
        let (pending, _) = fx.prepare(&store, "pending").unwrap();
        store.change_grant(&first.id, 0, Some(true)).unwrap();
        assert!(store.claim(&pending).is_err());
        assert!(store.change_grant(&first.id, 0, Some(false)).is_err());
        drop(store);
        let store = fx.open();
        let mut workspace = store.inspect(&fx.workspace).unwrap();
        workspace.rule = Some(Rule::Edit);
        store.save(1, &[workspace]).unwrap();
        assert!(fx.prepare(&store, "blocked").is_err());
        let current = &store.saved_grants().unwrap()["grants"][0];
        assert_eq!(current["blocked"], true);
        assert_eq!(current["fallback"], "allow");
        assert_eq!(current["lastTask"], "writer");
        store.change_grant(&first.id, 2, Some(false)).unwrap();
        assert!(!fx.prepare(&store, "again").unwrap().1);
    }

    #[test]
    fn listing_and_search_exclude_restricted_children_even_after_a_rename() {
        let fx = Fixture::new();
        let store = fx.open();
        let mut root = store.inspect(&fx.workspace).unwrap();
        root.rule = Some(Rule::Read);
        let input = fx.workspace.join("input");
        fs::create_dir(&input).unwrap();
        let mut child = store.inspect(&input).unwrap();
        child.rule = Some(Rule::Deny);
        store.save(0, &[root, child]).unwrap();
        let filter = store.read_filter().unwrap();
        assert!(filter.includes(&fx.workspace));
        assert!(!filter.includes(&input));
        let renamed = fx.workspace.join("other");
        fs::rename(input, &renamed).unwrap();
        assert!(!filter.includes(&renamed));
        assert!(!filter.includes(&fx.file.parent().unwrap().canonicalize().unwrap()));
    }

    #[test]
    fn single_owner_partitions_rules_and_does_not_grant_replacement_directories() {
        let fx = Fixture::new();
        let store = fx.open();
        assert!(Store::open(&fx.file, "b".repeat(64)).is_err());
        let mut edit = store.inspect(&fx.workspace).unwrap();
        edit.rule = Some(Rule::Edit);
        assert_eq!(store.save(0, &[edit.clone()]).unwrap(), 1);
        assert!(store.save(0, &[edit.clone()]).is_err());
        drop(store);
        let other = Store::open(&fx.file, "b".repeat(64)).unwrap();
        assert!(other.settings().unwrap().1.is_empty());
        drop(other);
        let store = fx.open();
        assert_eq!(
            store.evaluate(&fx.workspace, Impact::ProtectedReplace).unwrap(),
            Some(Decision::Confirm)
        );
        fs::rename(&fx.workspace, fx.root.join("old")).unwrap();
        fs::create_dir(&fx.workspace).unwrap();
        assert_eq!(store.evaluate(&fx.workspace, Impact::Create).unwrap(), None);
        assert!(store.save(1, std::slice::from_ref(&edit)).is_err());
        let mut fresh = store.inspect(&fx.workspace).unwrap();
        assert_ne!(fresh.object, edit.object);
        edit.rule = None;
        fresh.rule = Some(Rule::Read);
        store.save(1, &[edit, fresh.clone()]).unwrap();
        drop(store);
        let (_, saved) = fx.open().settings().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].object, fresh.object);
        assert_eq!(saved[0].rule, Some(Rule::Read));
    }
    #[test]
    fn expired_or_modified_request_cannot_be_approved_or_claimed() {
        let fx = Fixture::new();
        let store = fx.open();
        let target = fx.workspace.join("other");
        assert!(store
            .prepare(
                "expired",
                false,
                Some("route"),
                None,
                None,
                None,
                &fx.workspace,
                &target,
                Some(crate::subagent::ledger::now_ms()),
                json!({"path":target,"content":"original","create_only":true})
            )
            .is_err());
        let (req, _) = fx.prepare(&store, "current").unwrap();
        let mut changed = req.clone();
        changed.arguments["content"] = json!("changed");
        assert!(store.answer(&changed, Answer::Once).is_err());
        store.answer(&req, Answer::Once).unwrap();
        assert!(store.claim(&changed).is_err());
        store.cancel("current").unwrap();
        assert!(store.claim(&req).is_err());
    }

    #[test]
    fn preflight_failure_only_retires_the_matching_unused_approval() {
        let fx = Fixture::new();
        let store = fx.open();
        let (req, _) = fx.prepare(&store, "current").unwrap();
        store.answer(&req, Answer::Once).unwrap();
        let mut changed = req.clone();
        changed.arguments["content"] = json!("changed");
        store.fail_unclaimed(&changed).unwrap();
        assert!(store.has_waiting("current").unwrap());
        store.fail_unclaimed(&req).unwrap();
        assert!(!store.has_waiting("current").unwrap());
        assert!(store.claim(&req).is_err());

        let (claimed, _) = fx.prepare(&store, "another").unwrap();
        store.answer(&claimed, Answer::Once).unwrap();
        store.claim(&claimed).unwrap();
        store.fail_unclaimed(&claimed).unwrap();
        store.finish(&claimed, true).unwrap();
        drop(store);
        assert!(fx.open().waiting().unwrap().is_empty());
    }

    #[test]
    fn failed_revocation_blocks_old_grant_after_restart_until_saved() {
        let fx = Fixture::new();
        let store = fx.open();
        let mut entry = store.inspect(&fx.workspace).unwrap();
        entry.rule = Some(Rule::Edit);
        store.save(0, &[entry.clone()]).unwrap();
        store.db.lock().unwrap().execute_batch("CREATE TEMP TRIGGER fail BEFORE INSERT ON rules BEGIN SELECT RAISE(ABORT,'write failed'); END;").unwrap();
        entry.rule = Some(Rule::Read);
        assert!(store.save(1, &[entry.clone()]).is_err());
        assert!(fx.prepare(&store, "one").is_err());
        drop(store);
        let store = fx.open();
        assert!(fx.prepare(&store, "two").is_err());
        assert_eq!(store.save(1, &[entry]).unwrap(), 2);
        assert!(fx.prepare(&store, "three").unwrap().1);
    }

    #[test]
    fn stale_replies_revocation_and_cancel_cannot_commit() {
        let fx = Fixture::new();
        let store = fx.open();
        let (req, ask) = fx.prepare(&store, "one").unwrap();
        assert!(ask);
        let mut entry = store.inspect(&fx.workspace).unwrap();
        entry.rule = Some(Rule::Read);
        store.save(0, &[entry.clone()]).unwrap();
        assert!(store.answer(&req, Answer::Once).is_err());
        let req = store.waiting().unwrap().remove(0).0;
        store.answer(&req, Answer::Once).unwrap();
        assert!(store.answer(&req, Answer::Once).is_err());
        entry.rule = Some(Rule::DenyEdit);
        store.save(1, &[entry]).unwrap();
        assert!(store.claim(&req).is_err());
        assert!(fx.prepare(&store, "two").is_err());
        store.cancel("one").unwrap();
        assert!(store.waiting().unwrap().is_empty());
    }
    #[test]
    fn one_attempt_survives_restart_and_a_missing_receipt_cannot_be_replayed() {
        let fx = Fixture::new();
        let store = fx.open();
        let (req, _) = fx.prepare(&store, "one").unwrap();
        store.answer(&req, Answer::Once).unwrap();
        drop(store);
        let store = fx.open();
        assert!(store.waiting().unwrap()[0].1);
        store.claim(&req).unwrap();
        assert!(store.claim(&req).is_err());
        drop(store);
        let store = fx.open();
        assert!(store.waiting().unwrap().is_empty());
        assert!(store.claim(&req).is_err());
        assert!(fx.prepare(&store, "one").is_err());
        let (denied, _) = fx.prepare(&store, "two").unwrap();
        store.answer(&denied, Answer::Deny).unwrap();
        assert!(fx.prepare(&store, "two").is_err());
        let (new, _) = fx.prepare(&store, "three").unwrap();
        fs::write(&new.target, "existing").unwrap();
        assert!(store.answer(&new, Answer::Once).is_err());
    }
    #[test]
    fn moving_a_task_rechecks_rules_without_granting_access() {
        let fx = Fixture::new();
        let store = fx.open();
        let child = fx.workspace.join("new task folder");
        fs::create_dir(&child).unwrap();
        let folder = store.inspect(&child).unwrap();
        let verify = |revision| store.task_directory(&folder.path, &folder.object, revision);
        let version = store.current_revision().unwrap();
        verify(Some(version)).unwrap();
        assert_eq!(store.evaluate(&child, Impact::Create).unwrap(), None);

        let mut top = store.inspect(&fx.workspace).unwrap();
        top.rule = Some(Rule::Read);
        let read = store.save(version, &[top.clone()]).unwrap();
        assert!(verify(Some(version)).is_err());
        verify(Some(read)).unwrap();
        assert_ne!(store.evaluate(&child, Impact::Create).unwrap(), Some(Decision::Allow));
        top.rule = Some(Rule::Deny);
        let denied = store.save(read, &[top]).unwrap();
        assert!(verify(Some(denied)).is_err());
        assert!(verify(None).is_err());
    }

    #[test]
    fn removal_restores_inheritance_but_ask_blocks_it_and_prohibition_always_wins() {
        let fx = Fixture::new();
        let store = fx.open();
        let child = fx.workspace.join("nested");
        fs::create_dir(&child).unwrap();
        let mut top = store.inspect(&fx.workspace).unwrap();
        top.rule = Some(Rule::Edit);
        let mut local = store.inspect(&child).unwrap();
        local.rule = Some(Rule::Ask);
        store.save(0, &[top.clone(), local.clone()]).unwrap();
        assert_eq!(
            store.evaluate(&child, Impact::Read).unwrap(),
            Some(Decision::Ask)
        );
        local.rule = None;
        store.save(1, &[local.clone()]).unwrap();
        assert_eq!(
            store.evaluate(&child, Impact::Create).unwrap(),
            Some(Decision::Allow)
        );
        top.rule = Some(Rule::Deny);
        local.rule = Some(Rule::Edit);
        store.save(2, &[top, local]).unwrap();
        assert_eq!(
            store.evaluate(&child, Impact::Read).unwrap(),
            Some(Decision::Deny)
        );
    }
}
