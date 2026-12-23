use super::{Request, Store};
use anyhow::{ensure, Context, Result};
use rusqlite::params;
use std::path::PathBuf;

impl Request {
    pub fn proposed_copy(&self) -> Option<PathBuf> {
        let number = self.copy_number?;
        let mut name = self.target.file_stem()?.to_owned();
        name.push(format!(" ({number})"));
        if let Some(ext) = self.target.extension() {
            name.push(".");
            name.push(ext);
        }
        Some(self.target.with_file_name(name))
    }
}

impl Store {
    // A competing writer may have won between preparation and approval.
    pub fn defer_collision(&self, req: &Request) -> Result<bool> {
        if req.existing.is_some() {
            return Ok(false);
        }
        if req.copy_number.is_some() {
            return Ok(true);
        }
        if !req.target.try_exists()? {
            return Ok(false);
        }
        let mut next = req.clone();
        next.copy_number = Some(2);
        next.verify()?;
        let db = self.db.lock().unwrap();
        self.check_operation(&db, &next)?;
        ensure!(db.execute("UPDATE operations SET snapshot=? WHERE subject=? AND id=? AND state IN ('pending','approved') AND snapshot=?",
            params![serde_json::to_string(&next)?, self.subject, req.id, serde_json::to_string(req)?])? == 1, "Request changed");
        Ok(true)
    }

    // Consume exactly the displayed choice. No path or content comes from the page.
    pub fn decide_copy(&self, req: &Request, number: u32, save: bool) -> Result<Option<Request>> {
        ensure!(
            req.copy_number == Some(number) && req.existing.is_none(),
            "Proposal changed"
        );
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let before = serde_json::to_string(req)?;
        if !save {
            ensure!(tx.execute("UPDATE operations SET state='denied', snapshot=NULL WHERE subject=? AND id=? AND state='approved' AND snapshot=?",
                params![self.subject, req.id, before])? == 1, "Delivery expired");
            tx.commit()?;
            return Ok(None);
        }
        self.ready()?;
        ensure!(req.revision == self.revision(&tx)?, "Permission changed");
        req.verify()?;
        self.check_operation(&tx, req)?;
        let target = req.proposed_copy().context("Missing copy name")?;
        crate::tools::file::validate_write_components(std::path::Path::new(
            target.file_name().context("Missing name")?,
        ))?;
        let mut next = req.clone();
        match target.symlink_metadata() {
            Ok(_) => next.copy_number = Some(number.checked_add(1).context("Too many copies")?),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                next.copy_number = None;
                next.arguments["path"] = serde_json::json!(target);
                next.target = target;
                next.verify()?;
                self.check_operation(&tx, &next)?;
            }
            Err(err) => return Err(err.into()),
        }
        ensure!(tx.execute("UPDATE operations SET snapshot=? WHERE subject=? AND id=? AND state='approved' AND snapshot=?",
            params![serde_json::to_string(&next)?,self.subject,req.id,before])? == 1, "Delivery expired");
        tx.commit()?;
        Ok(Some(next))
    }
}
