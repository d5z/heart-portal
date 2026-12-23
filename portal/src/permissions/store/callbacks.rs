//! A lost acknowledgement is never a reason to repeat a managed callback.
use super::Store;
use crate::heart_callback::{CallbackConfig, Receipt, CALLBACK_PAYLOAD_MAX_BYTES};
use anyhow::{ensure, Result};
use rusqlite::{params, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};

impl Store {
    pub(crate) async fn callback(
        &self,
        cfg: &CallbackConfig,
        event: &str,
        payload: &Value,
        check_only: bool,
    ) -> Result<Receipt> {
        let body = serde_json::to_vec(payload)?;
        ensure!(
            body.len() <= CALLBACK_PAYLOAD_MAX_BYTES,
            "Callback too large"
        );
        let fingerprint = Sha256::new()
            .chain_update(cfg.url.as_bytes())
            .chain_update([0])
            .chain_update(&body)
            .finalize();
        {
            let db = self.db.lock().unwrap();
            let key = params![self.subject, event, &fingerprint[..]];
            if check_only
                || db.execute(
                    "INSERT OR IGNORE INTO callback_attempts VALUES (?1,?2,?3,'unknown')",
                    key,
                )? == 0
            {
                let outcome: Option<String> = db.query_row(
                    "SELECT outcome FROM callback_attempts WHERE subject=?1 AND event=?2 AND fingerprint=?3",
                    key, |row| row.get(0),
                ).optional()?;
                return Ok(match outcome.as_deref() {
                    Some("accepted") => Receipt::Accepted,
                    Some("rejected") => Receipt::Rejected,
                    _ => Receipt::Unknown,
                });
            }
        }
        // Do not keep the database lock during network I/O. A concurrent reader
        // or a restarted client will see the pending attempt as unconfirmed.
        let (receipt, outcome) = match cfg.post(body).await {
            Ok(response) if response.status().is_success() => (Receipt::Accepted, "accepted"),
            Ok(response)
                if response.status().is_client_error()
                    && response.status() != reqwest::StatusCode::REQUEST_TIMEOUT =>
            {
                (Receipt::Rejected, "rejected")
            }
            _ => return Ok(Receipt::Unknown),
        };
        self.db.lock().unwrap().execute(
            "UPDATE callback_attempts SET outcome=?4 WHERE subject=?1 AND event=?2 AND fingerprint=?3",
            params![self.subject, event, &fingerprint[..], outcome],
        )?;
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heart_callback::HeartCallback;
    use axum::{http::StatusCode, routing::post, Router};
    use serde_json::json;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    #[tokio::test]
    async fn managed_callbacks_do_not_replay_after_lost_or_late_receipts() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let app = Router::new().route(
            "/",
            post(move || {
                let n = count.fetch_add(1, Ordering::SeqCst);
                async move {
                    match n {
                        0 => StatusCode::GATEWAY_TIMEOUT,
                        1 => StatusCode::ACCEPTED,
                        _ => StatusCode::FORBIDDEN,
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let callback = HeartCallback::new();
        callback.set(
            format!("http://{}/", listener.local_addr().unwrap()),
            "fixture".into(),
            "test".into(),
        );
        let cfg = callback.config().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&root).unwrap();
        let open = || Store::open(&root.join("client"), "a".repeat(64)).unwrap();
        let body = json!({"result":"first"});
        for (id, expected) in [
            ("timeout", Receipt::Unknown),
            ("ok", Receipt::Accepted),
            ("denied", Receipt::Rejected),
        ] {
            let store = open();
            assert_eq!(
                store.callback(&cfg, id, &body, true).await.unwrap(),
                Receipt::Unknown
            );
            assert_eq!(
                store.callback(&cfg, id, &body, false).await.unwrap(),
                expected
            );
            drop(store);
            let reopened = open();
            assert_eq!(
                reopened.callback(&cfg, id, &body, false).await.unwrap(),
                expected
            );
            assert_eq!(
                reopened
                    .callback(&cfg, id, &json!({}), false)
                    .await
                    .unwrap(),
                Receipt::Unknown
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
}
