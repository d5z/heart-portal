// File writes can outlive the relay response. Store only digests and small receipts,
// never file bodies or the context excerpt returned by an edit.
use super::CallerContext;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Default)]
pub(super) struct Receipts(Mutex<VecDeque<Arc<Entry>>>);
struct Entry {
    key: [u8; 32],
    fingerprint: [u8; 32],
    result: OnceLock<Value>,
}

enum Lookup {
    New(Arc<Entry>),
    Cached(Result<Value>),
}

impl Receipts {
    pub async fn run(
        &self,
        caller: CallerContext<'_>,
        name: &str,
        args: &Value,
        execute: impl std::future::Future<Output = Result<Value>>,
        verify_source: impl std::future::Future<Output = Result<()>>,
    ) -> Result<Value> {
        let id = args["request_id"].as_str().context("Missing request_id")?;
        ensure!(
            !id.is_empty()
                && id.len() <= 80
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "Invalid request_id"
        );
        let key: [u8; 32] =
            Sha256::digest(serde_json::to_vec(&(caller.scene, caller.task, id))?).into();
        let fingerprint = Sha256::digest(serde_json::to_vec(&(name, args))?).into();
        let query = name == "portal_file_manage" && args["action"] == "status";
        let entry = {
            let mut entries = self.0.lock().unwrap();
            if let Some(entry) = entries.iter().find(|e| e.key == key) {
                if !query && entry.fingerprint != fingerprint {
                    Lookup::Cached(Err(anyhow::anyhow!(
                        "request_conflict: request_id was used for different arguments"
                    )))
                } else {
                    // The executor owns the only other reference. A dropped future can have
                    // reached the OS, so its missing response never authorizes another write.
                    let mut result = entry.result.get().cloned().unwrap_or_else(|| {
                        let status = if Arc::strong_count(entry) == 1 {
                            "unknown"
                        } else {
                            "pending"
                        };
                        receipt(id, status, None)
                    });
                    result["replayed"] = true.into();
                    Lookup::Cached(Ok(result))
                }
            } else if query {
                Lookup::Cached(Ok(receipt(id, "unknown", None)))
            } else {
                if entries.len() == 1024 {
                    let index = entries
                        .iter()
                        .position(|entry| Arc::strong_count(entry) == 1)
                        .context("Too many pending file operations")?;
                    entries.remove(index);
                }
                let entry = Arc::new(Entry {
                    key,
                    fingerprint,
                    result: OnceLock::new(),
                });
                entries.push_back(entry.clone());
                Lookup::New(entry)
            }
        };
        // Never hold the receipt mutex across an interactive confirmation.
        let entry = match entry {
            Lookup::New(entry) => entry,
            Lookup::Cached(result) => {
                verify_source.await?;
                return result;
            }
        };
        let mut result = match execute.await {
            Ok(result) => result,
            Err(error) => {
                let mut failure = receipt(id, "failed", None);
                failure["isError"] = true.into();
                failure["content"][0]["text"] = error.to_string().into();
                let _ = entry.result.set(failure);
                return Err(error);
            }
        };
        let status = if result["isError"] == true {
            "failed"
        } else {
            "completed"
        };
        let _ = entry.result.set(receipt(id, status, Some(&result)));
        result["request_id"] = id.into();
        result["status"] = status.into();
        Ok(result)
    }
}

fn receipt(id: &str, status: &str, result: Option<&Value>) -> Value {
    let mut value = json!({"request_id":id,"status":status});
    if let Some(result) = result {
        for key in [
            "receipt",
            "path",
            "preview_link",
            "bytes",
            "bytes_written",
            "sha256",
            "isError",
        ] {
            if let Some(field) = result.get(key) {
                value[key] = field.clone();
            }
        }
    }
    value["content"] = json!([{"type":"text","text":value.to_string()}]);
    value
}
