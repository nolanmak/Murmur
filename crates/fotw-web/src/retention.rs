//! How long a new meeting is kept before the whole meeting is deleted.
//!
//! Recording refuses to start until this is set, so the dashboard must be
//! able to set it: otherwise Start points at a terminal command.
use serde::{Deserialize, Deserializer, Serialize};

/// A positive whole number of days. Zero is refused at parse time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetentionSettingsDoc {
    /// Days from capture start until a new meeting expires.
    #[serde(deserialize_with = "positive_days")]
    pub meeting_days: u32,
}

fn positive_days<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    let days = u32::deserialize(deserializer)?;
    if days == 0 {
        return Err(serde::de::Error::custom("meeting_days must be positive"));
    }
    Ok(days)
}

/// The saved lifetime for future recordings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetentionSettingsResponse {
    /// Absent until explicitly chosen; never filled with a guessed default.
    pub meeting_days: Option<u32>,
    /// Storage failure.
    pub error: Option<String>,
}

/// Daemon persistence seam.
pub trait RetentionControl: std::fmt::Debug + Send + Sync {
    /// Read the saved lifetime.
    fn read(&self) -> RetentionSettingsResponse;
    /// Save the lifetime for recordings started after this call.
    ///
    /// # Errors
    /// Storage failure or a refused value.
    fn set(&self, settings: RetentionSettingsDoc) -> Result<(), String>;
}

/// Authenticated GET.
pub async fn get(
    axum::extract::State(state): axum::extract::State<crate::AppState>,
) -> axum::response::Response {
    let Some(control) = state.retention() else {
        return crate::ingress::not_found();
    };
    match tokio::task::spawn_blocking(move || control.read()).await {
        Ok(doc) => crate::api::json(&state, &doc),
        Err(_) => crate::api::server_error(),
    }
}

/// Authenticated POST, using the same ingress guard as other settings.
pub async fn post(
    axum::extract::State(state): axum::extract::State<crate::AppState>,
    body: Result<axum::Json<RetentionSettingsDoc>, axum::extract::rejection::JsonRejection>,
) -> axum::response::Response {
    let Some(control) = state.retention() else {
        return crate::ingress::not_found();
    };
    let Ok(axum::Json(doc)) = body else {
        return crate::ingress::not_found();
    };
    match tokio::task::spawn_blocking(move || {
        let error = control.set(doc).err();
        let mut response = control.read();
        if error.is_some() {
            response.error = error;
        }
        response
    })
    .await
    {
        Ok(doc) => crate::api::json(&state, &doc),
        Err(_) => crate::api::server_error(),
    }
}
