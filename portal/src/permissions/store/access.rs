//! Access mode is a subject preference, never a tool argument or a directory grant.
use super::*;
use tokio::sync::{oneshot, watch};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct AccessMode {
    pub full: bool,
    pub revision: i64,
}

pub(crate) struct Access {
    value: watch::Sender<AccessMode>,
    stop_marker: PathBuf,
    runs: Mutex<Vec<RunningCommand>>,
    files: Mutex<std::collections::HashMap<String, watch::Sender<()>>>,
    pub(super) reads: watch::Sender<()>,
    recovering: bool,
    pub(super) revoking: AtomicBool,
}

impl Access {
    pub(super) fn open(db: &Connection, subject: &str, dir: &Path) -> Result<Self> {
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS access_modes(
            subject TEXT PRIMARY KEY, full INTEGER NOT NULL, revision INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS active_access(subject TEXT PRIMARY KEY)",
        )?;
        // Own a durable dirty bit before accepting any work. If the volume
        // later becomes unwritable we need no *new* write to fail closed.
        let recovering =
            db.execute("INSERT OR IGNORE INTO active_access VALUES(?)", [subject])? == 0;
        let mode = db
            .query_row(
                "SELECT full, revision FROM access_modes WHERE subject=?",
                [subject],
                |row| {
                    Ok(AccessMode {
                        full: row.get(0)?,
                        revision: row.get(1)?,
                    })
                },
            )
            .optional()?
            .unwrap_or_default();
        Ok(Self {
            value: watch::channel(mode).0,
            stop_marker: dir.join(format!("{subject}.restore-standard")),
            runs: Mutex::default(),
            files: Mutex::default(),
            reads: watch::channel(()).0,
            recovering,
            revoking: AtomicBool::new(false),
        })
    }
}

pub(crate) type PendingExits = Vec<oneshot::Receiver<bool>>;

struct RunningCommand {
    sandbox: Option<(PathBuf, Option<String>)>,
    cancel: watch::Sender<bool>,
    exit: oneshot::Receiver<bool>,
}

impl Drop for Store {
    fn drop(&mut self) {
        if std::thread::panicking() || self.ready().is_err() {
            return;
        }
        let (Ok(db), Ok(runs)) = (self.db.get_mut(), self.access.runs.get_mut()) else {
            return;
        };
        if runs
            .iter_mut()
            .any(|run| !matches!(run.exit.try_recv(), Ok(true)))
        {
            return;
        }
        if let Err(error) = db.execute(
            "DELETE FROM active_access WHERE subject=?
              AND NOT EXISTS(SELECT 1 FROM operations WHERE subject=? AND state='attempt')",
            params![self.subject, self.subject],
        ) {
            tracing::warn!(%error,"Could not confirm clean permission shutdown");
        }
    }
}

// Each managed process retains its own revocation signal through exit,
// including after the request that started a background command has returned.
pub(crate) struct HostRun {
    pub(crate) submission: Option<String>,
    pub(crate) mode: watch::Receiver<bool>,
    exit: oneshot::Sender<bool>,
}
impl HostRun {
    pub fn check(&self) -> Result<()> {
        ensure!(
            !self.mode.has_changed()? && *self.mode.borrow(),
            "Command permission revoked before launch"
        );
        Ok(())
    }
    pub async fn revoked(run: &mut Option<Self>) {
        match run {
            Some(run) => {
                let _ = run.mode.changed().await;
            }
            None => std::future::pending().await,
        }
    }
    pub fn finish(self, confirmed: bool) {
        let _ = self.exit.send(confirmed);
    }
}

impl Store {
    pub fn access_mode(&self) -> AccessMode {
        *self.access.value.borrow()
    }
    pub(super) fn recover_access_mode(&self) -> Result<()> {
        if self.access.recovering || self.access.stop_marker.try_exists()? {
            let saved = self.access_mode();
            if saved.full {
                self.save_access_mode(saved.revision, false)?;
            } else if self.access.stop_marker.try_exists()? {
                std::fs::remove_file(&self.access.stop_marker)?;
            }
        }
        Ok(())
    }

    pub fn watch_access(&self, expected: AccessMode) -> Result<watch::Receiver<AccessMode>> {
        let mode = self.access.value.subscribe();
        self.ready()?;
        ensure!(*mode.borrow() == expected, "Access mode changed");
        Ok(mode)
    }

    pub fn host_run(&self, expected: AccessMode) -> Result<HostRun> {
        let _db = self.db.lock().unwrap();
        ensure!(expected.full, "Full access required");
        self.watch_access(expected)?;
        Ok(self.register_run(None))
    }

    fn register_run(&self, sandbox: Option<(PathBuf, Option<String>)>) -> HostRun {
        let (exit, receiver) = oneshot::channel();
        let (cancel, mode) = watch::channel(true);
        let mut runs = self.access.runs.lock().unwrap();
        runs.retain_mut(|run| {
            matches!(
                run.exit.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            )
        });
        runs.push(RunningCommand {
            sandbox,
            cancel,
            exit: receiver,
        });
        HostRun { mode, exit, submission: None }
    }

    pub fn sandbox_run(
        &self,
        root: &Path,
        revision: i64,
        grant: Option<String>,
    ) -> Result<HostRun> {
        let root = root.canonicalize()?;
        let db = self.db.lock().unwrap();
        ensure!(
            self.revision(&db)? == revision,
            "Sandbox permissions changed"
        );
        self.check_mount(&db, &root)?;
        Ok(self.register_run(Some((root, grant))))
    }

    fn revoke_runs(
        &self,
        matches: impl Fn(Option<&(PathBuf, Option<String>)>) -> bool,
    ) -> PendingExits {
        let mut pending = Vec::new();
        let mut runs = self.access.runs.lock().unwrap();
        runs.retain_mut(|run| {
            matches!(
                run.exit.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            )
        });
        for run in runs.extract_if(.., |run| matches(run.sandbox.as_ref())) {
            run.cancel.send_replace(false);
            pending.push(run.exit);
        }
        pending
    }

    pub(super) fn change_resources(&self, paths: &[Entry]) -> PendingExits {
        self.access.reads.send_replace(());
        self.revoke_runs(|sandbox| {
            sandbox.is_some_and(|(root, _)| {
                paths.iter().any(|entry| {
                    entry.rule != Some(Rule::Edit)
                        && (entry.path.starts_with(root)
                            || root.starts_with(&entry.path)
                            || identity(&entry.path).ok().as_ref() != Some(&entry.object))
                })
            })
        })
    }

    // Subscribe before consulting Desktop, so a revocation during that
    // lookup, a long read or a wait for the mutation lock cannot be missed.
    pub fn watch_sandbox(&self, id: &str) -> watch::Receiver<()> {
        let mut files = self.access.files.lock().unwrap();
        files.retain(|_, signal| signal.receiver_count() > 0);
        files.entry(id.to_owned()).or_insert_with(|| watch::channel(()).0).subscribe()
    }

    pub async fn revoke_sandbox(&self, id: &str) -> serde_json::Value {
        self.access.files.lock().unwrap().remove(id);
        let runs = self
            .revoke_runs(|sandbox| sandbox.is_some_and(|(_, grant)| grant.as_deref() == Some(id)));
        Self::stop_report(runs).await
    }

    pub async fn stop_report(runs: PendingExits) -> serde_json::Value {
        let (stopped, unconfirmed) = Self::wait_for_exit(runs).await;
        tracing::info!(stopped, unconfirmed, "Directory permission updated");
        serde_json::json!({"stopped":stopped,"unconfirmed":unconfirmed})
    }

    pub async fn guard_read<T>(
        &self,
        mode: AccessMode,
        revision: i64,
        operation: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        let mut changed = self.access.reads.subscribe();
        let mut access = self.watch_access(mode)?;
        ensure!(
            self.current_revision()? == revision,
            "File permission changed"
        );
        tokio::select! {
            biased;
            _ = changed.changed() => anyhow::bail!("File permission revoked during read"),
            _ = access.changed() => anyhow::bail!("Access mode changed during read"),
            result = operation => {
                ensure!(self.current_revision()? == revision && self.access_mode() == mode
                    && !changed.has_changed()? && !access.has_changed()?, "File permission changed during read");
                result
            }
        }
    }

    // Drop the outstanding HTTP review when a user switches modes. This also
    // closes its desktop dialog. Never mint an 'always' or task permission.
    pub async fn full_access_enabled(&self) -> Result<AccessMode> {
        let mut receiver = self.access.value.subscribe();
        let value = *receiver.wait_for(|mode| mode.full).await?;
        Ok(value)
    }

    fn save_access_mode(
        &self,
        revision: i64,
        full: bool,
    ) -> Result<(AccessMode, Vec<oneshot::Receiver<bool>>)> {
        let mut db = self.db.lock().unwrap();
        if full {
            self.ready()?;
            ensure!(!self.access.stop_marker.try_exists()?, "Standard access recovery pending");
        }
        let current = self.access_mode();
        ensure!(current.revision == revision, "Access mode changed");
        if full == current.full {
            return Ok((current, vec![]));
        }
        let next = AccessMode {
            full,
            revision: revision + 1,
        };
        let mut pending = Vec::new();
        if !full {
            // Fail closed even when the settings volume cannot be written.
            self.access.revoking.store(true, Ordering::Release);
            self.access.value.send_modify(|_| {});
            pending = self.revoke_runs(|scope| scope.is_none());
            // Record the tightening independently of SQLite. If its transaction
            // fails or the engine exits, the next owner must finish it first.
            File::options()
                .write(true)
                .create(true)
                .truncate(false)
                .open(&self.access.stop_marker)?
                .sync_all()?;
        }
        let tx = db.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO access_modes VALUES (?,?,?)",
            params![self.subject, full, next.revision],
        )?;
        if !full {
            tx.execute("DELETE FROM file_grants WHERE subject=? AND task<>''", [&self.subject])?;
            // Previously approved but not yet claimed file steps must be judged
            // again. Keep their snapshots; never re-dispatch a suspended task.
            tx.execute(
                "UPDATE subjects SET revision=revision+1 WHERE subject=?",
                [&self.subject],
            )?;
        }
        self.refresh_decisions(&tx, self.revision(&tx)?, Some(next), |_| true)?;
        tx.commit()?;
        // Once SQLite commits standard access, a leftover marker only
        // requires cleanup. Do not publish the old mode on cleanup failure.
        if !full {
            if let Err(error) = std::fs::remove_file(&self.access.stop_marker) {
                tracing::warn!(%error, "Standard access saved, recovery marker cleanup pending");
            }
        }
        self.access.value.send_replace(next);
        self.access.revoking.store(false, Ordering::Release);
        self.access.reads.send_replace(());
        Ok((next, pending))
    }

    async fn wait_for_exit(runs: Vec<oneshot::Receiver<bool>>) -> (usize, usize) {
        let mut stopped = 0;
        let mut unconfirmed = 0;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        for run in runs {
            if matches!(tokio::time::timeout_at(deadline, run).await, Ok(Ok(true))) {
                stopped += 1;
            } else {
                unconfirmed += 1;
            }
        }
        (stopped, unconfirmed)
    }

    pub async fn change_access_mode(&self, revision: i64, full: bool) -> Result<serde_json::Value> {
        let (mode, runs) = self.save_access_mode(revision, full)?;
        let (stopped, unconfirmed) = Self::wait_for_exit(runs).await;
        tracing::info!(
            full,
            revision = mode.revision,
            stopped,
            unconfirmed,
            "Desktop access mode saved"
        );
        Ok(
            serde_json::json!({"full":mode.full,"revision":mode.revision,"stopped":stopped,"unconfirmed":unconfirmed}),
        )
    }
}
