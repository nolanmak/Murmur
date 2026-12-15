//! Meeting lifetime is set through the normal authenticated settings ingress,
//! so the dashboard can unblock Start without a terminal.
mod common;
use fotw_web::retention::*;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
#[derive(Debug)]
struct Fake {
    stored: Mutex<Option<u32>>,
    writes: AtomicUsize,
}
impl RetentionControl for Fake {
    fn read(&self) -> RetentionSettingsResponse {
        RetentionSettingsResponse {
            meeting_days: *self.stored.lock().unwrap(),
            error: None,
        }
    }
    fn set(&self, doc: RetentionSettingsDoc) -> Result<(), String> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        *self.stored.lock().unwrap() = Some(doc.meeting_days);
        Ok(())
    }
}
async fn rig() -> (common::Harness, Arc<Fake>) {
    let h = common::start().await;
    let c = Arc::new(Fake {
        stored: Mutex::new(None),
        writes: AtomicUsize::new(0),
    });
    h.state.set_retention(c.clone());
    (h, c)
}
#[tokio::test]
async fn unconfigured_lifetime_reads_as_absent_not_a_guessed_default() {
    let (h, _) = rig().await;
    let response = h.get("/api/settings/retention", &h.authorised()).await;
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_str(&response.body).unwrap();
    assert!(body["meeting_days"].is_null());
}
#[tokio::test]
async fn authorised_save_sets_the_lifetime_for_future_recordings() {
    let (h, c) = rig().await;
    let response = h
        .post(
            "/api/settings/retention",
            &h.authorised(),
            Some(r#"{"meeting_days":1826}"#),
        )
        .await;
    assert_eq!(response.status, 200);
    assert!(response.header("content-security-policy").is_some());
    let body: serde_json::Value = serde_json::from_str(&response.body).unwrap();
    assert_eq!(body["meeting_days"], 1826);
    assert_eq!(*c.stored.lock().unwrap(), Some(1826));
}
#[tokio::test]
async fn unauthenticated_zero_negative_or_malformed_writes_change_nothing() {
    let (h, c) = rig().await;
    let valid = r#"{"meeting_days":30}"#;
    for response in [
        h.get("/api/settings/retention", &h.anonymous()).await,
        h.post("/api/settings/retention", &h.anonymous(), Some(valid))
            .await,
        h.post("/api/settings/retention", &h.authorised(), Some("{}"))
            .await,
        h.post(
            "/api/settings/retention",
            &h.authorised(),
            Some(r#"{"meeting_days":0}"#),
        )
        .await,
        h.post(
            "/api/settings/retention",
            &h.authorised(),
            Some(r#"{"meeting_days":-5}"#),
        )
        .await,
        h.post(
            "/api/settings/retention",
            &h.authorised(),
            Some(r#"{"meeting_days":"30"}"#),
        )
        .await,
        h.post(
            "/api/settings/retention",
            &h.authorised(),
            Some(r#"{"meeting_days":30,"audio_days":1}"#),
        )
        .await,
    ] {
        assert_eq!(response.status, 404);
        assert!(response.body.is_empty());
    }
    assert_eq!(c.writes.load(Ordering::SeqCst), 0);
}
