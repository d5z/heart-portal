//! Retry uncertain notifications without repeating confirmed or concurrent deliveries.
use super::Store;
use crate::heart_callback::{CallbackConfig, Receipt, CALLBACK_PAYLOAD_MAX_BYTES};
use anyhow::{ensure, Result};
use rusqlite::{params, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};

struct Sending<'a>(&'a Store, &'a str);

impl Drop for Sending<'_> {
    fn drop(&mut self) {
        self.0.callback_sends.lock().unwrap().remove(self.1);
    }
}

impl Store {
    pub(crate) async fn callback(
        &self,
        cfg: &CallbackConfig,
        event: &str,
        payload: &Value,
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
        if !self.callback_sends.lock().unwrap().insert(event.to_owned()) {
            return Ok(Receipt::Unknown);
        }
        let _sending = Sending(self, event);
        {
            let db = self.db.lock().unwrap();
            let key = params![self.subject, event, &fingerprint[..]];
            db.execute("INSERT OR IGNORE INTO callback_attempts VALUES (?1,?2,?3,'unknown')", key)?;
            let outcome: Option<String> = db.query_row(
                "SELECT outcome FROM callback_attempts WHERE subject=?1 AND event=?2 AND fingerprint=?3",
                key, |row| row.get(0),
            ).optional()?;
            match outcome.as_deref() {
                Some("accepted") => return Ok(Receipt::Accepted),
                Some("rejected") => return Ok(Receipt::Rejected),
                Some("unknown") => {}
                // Retrying this same conflicting request can never deliver it.
                None => return Ok(Receipt::Rejected),
                _ => return Ok(Receipt::Unknown),
            }
        }
        if let Some(id) = &cfg.work_submission {
            let scene = payload["scene_id"].as_str().unwrap_or_default();
            self.chats.begin_work_callback(id, scene)?;
        }
        let receipt = crate::heart_callback::deliver_body(cfg, event, body).await;
        let outcome = match receipt {
            Receipt::Accepted => "accepted",
            Receipt::Rejected => "rejected",
            Receipt::Unknown => return Ok(receipt),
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
    async fn managed_callbacks_retry_transient_failures_and_remember_terminal_receipts() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let app = Router::new().route(
            "/",
            post(move |headers: axum::http::HeaderMap, axum::Json(payload): axum::Json<Value>| {
                assert_eq!(headers["x-portal-submission"], "test-association");
                assert_eq!(payload, json!({"result":"first","scene_id":"scene"}));
                let n = count.fetch_add(1, Ordering::SeqCst);
                async move {
                    match n {
                        0 => StatusCode::GATEWAY_TIMEOUT,
                        1 => StatusCode::ACCEPTED,
                        2 => StatusCode::TOO_MANY_REQUESTS,
                        3 => StatusCode::OK,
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
        let mut cfg = callback.config().unwrap();
        cfg.work_submission = Some("test-association".into());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&root).unwrap();
        let open = || Store::open(&root.join("client"), "a".repeat(64)).unwrap();
        let body = json!({"result":"first","scene_id":"scene"});
        for (id, expected) in [
            ("timeout", Receipt::Accepted),
            ("busy", Receipt::Accepted),
            ("denied", Receipt::Rejected),
        ] {
            let store = open();
            if id == "busy" {
                assert_eq!(store.callback(&cfg, id, &body).await.unwrap(), Receipt::Unknown);
                store.chats.end("test-association");
            }
            assert_eq!(store.callback(&cfg, id, &body).await.unwrap(), expected);
            drop(store);
            let reopened = open();
            assert_eq!(
                reopened.callback(&cfg, id, &body).await.unwrap(),
                expected
            );
            assert_eq!(
                reopened
                    .callback(&cfg, id, &json!({}))
                    .await
                    .unwrap(),
                Receipt::Rejected
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 5);
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
}
