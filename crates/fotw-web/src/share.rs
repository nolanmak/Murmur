//! Share by email (#372): the HTTP side. Validation and sending live in the
//! daemon's [`ShareControl`]; this module only shapes requests and replies.

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::Response;
use serde::{Deserialize, Serialize};

use crate::assets::apply_security_headers;
use crate::state::AppState;

/// One invitee or suggestion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    /// Lowercase bare address.
    pub address: String,
    /// Display name, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// What the composer needs when it opens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    /// The From address.
    pub sender: String,
    /// The meeting title.
    pub title: String,
    /// The default subject.
    pub subject: String,
    /// The current summary's id, if any.
    pub summary_id: Option<String>,
    /// The body the current summary fills in, citations stripped.
    pub summary_body: Option<String>,
    /// Whether a notes attachment is available.
    pub has_notes: bool,
    /// Whether a transcript attachment is available.
    pub transcript_available: bool,
    /// The matched calendar event's invitees.
    pub invitees: Vec<Person>,
    /// Why invitees could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invitees_error: Option<String>,
}

/// The toggles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Include {
    /// Summary in body (recorded only; the body is what's sent).
    pub summary: bool,
    /// Attach the transcript.
    pub transcript: bool,
    /// Attach the notes.
    pub notes: bool,
}

/// `POST /api/meetings/{id}/share`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendBody {
    /// One per composer opening.
    pub client_token: String,
    /// Recipients as typed.
    pub to: Vec<String>,
    /// Subject as typed.
    pub subject: String,
    /// Body as typed.
    pub body: String,
    /// Toggles.
    pub include: Include,
    /// The summary version the composer loaded.
    #[serde(default)]
    pub summary_id: Option<String>,
    /// Check recipients without sending or recording anything.
    #[serde(default)]
    pub dry_run: bool,
}

/// The dry run's answer: indices into the cleaned recipient list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DryRun {
    /// The cleaned recipients.
    pub to: Vec<String>,
    /// Never shared with before.
    pub new: Vec<usize>,
    /// Outside the sender's domain.
    pub external: Vec<usize>,
}

/// A recorded send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Sent {
    /// The share id.
    pub share_id: String,
    /// `sending`, `sent`, `failed` or `unknown`.
    pub state: String,
    /// Why it failed or is unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

/// One history row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HistoryItem {
    /// The share id.
    pub id: String,
    /// When it was sent.
    pub created_ms: i64,
    /// Where it stands.
    pub state: String,
    /// The subject.
    pub subject: String,
    /// Who it went to.
    pub recipients: Vec<String>,
    /// Why it failed or is unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

/// The current summary's identity (D18).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SummaryCurrent {
    /// Its id, or `null` with no summary.
    pub summary_id: Option<String>,
    /// Its version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
}

/// `POST /api/settings/mail-account`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailAccount {
    /// `GOOGLE_WORKSPACE_CLI_CONFIG_DIR`.
    pub gws_profile_dir: String,
    /// Optional explicit `gws` path.
    #[serde(default)]
    pub gws_binary: String,
}

/// One suggestion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Suggestion {
    /// Lowercase bare address.
    pub address: String,
    /// Display name, when any source had one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `shared`, `invitee` or `google`.
    pub source: &'static str,
}

/// The suggest reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct Suggestions {
    /// At most 10, ranked.
    pub items: Vec<Suggestion>,
    /// Why Google contacts were unavailable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub google_error: Option<String>,
}

/// A refusal with its HTTP status. Codes only (#372 D10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The status to answer with.
    pub status: u16,
    /// The code.
    pub error: String,
    /// For `invalid_recipient`, which one.
    pub index: Option<usize>,
}

impl Failure {
    /// A failure with no index.
    #[must_use]
    pub fn new(status: u16, error: impl Into<String>) -> Self {
        Self {
            status,
            error: error.into(),
            index: None,
        }
    }
}

/// The daemon seam.
pub trait ShareControl: std::fmt::Debug + Send + Sync {
    /// The composer's opening state.
    ///
    /// # Errors
    ///
    /// A [`Failure`].
    fn draft(&self, meeting_id: &str) -> Result<Draft, Failure>;
    /// D7's check: nothing is sent or recorded.
    ///
    /// # Errors
    ///
    /// A [`Failure`].
    fn dry_run(&self, meeting_id: &str, body: &SendBody) -> Result<DryRun, Failure>;
    /// Send once. `true` in the pair means the token was already used.
    ///
    /// # Errors
    ///
    /// A [`Failure`] when refused before anything was recorded.
    fn send(&self, meeting_id: &str, body: &SendBody) -> Result<(Sent, bool), Failure>;
    /// The meeting's shares, newest first.
    ///
    /// # Errors
    ///
    /// A [`Failure`].
    fn history(&self, meeting_id: &str) -> Result<Vec<HistoryItem>, Failure>;
    /// The current summary's id and version.
    ///
    /// # Errors
    ///
    /// A [`Failure`].
    fn summary_current(&self, meeting_id: &str) -> Result<SummaryCurrent, Failure>;
    /// Save only the two mail-account fields (D17).
    ///
    /// # Errors
    ///
    /// A [`Failure`].
    fn set_mail_account(&self, account: &MailAccount) -> Result<(), Failure>;
    /// Ranked suggestions for `query`.
    fn suggest(&self, meeting_id: &str, query: &str) -> Suggestions;
}

fn reply<T: Serialize>(state: &AppState, status: StatusCode, value: &T) -> Response {
    let Ok(body) = serde_json::to_vec(value) else {
        return crate::api::server_error();
    };
    let mut response = Response::builder()
        .status(status)
        .body(Body::from(body))
        .expect("a JSON response is always constructible");
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    apply_security_headers(headers, state.csp());
    response
}

fn failure(state: &AppState, f: &Failure) -> Response {
    let status = StatusCode::from_u16(f.status).unwrap_or(StatusCode::BAD_REQUEST);
    let body = match f.index {
        Some(i) => serde_json::json!({ "error": f.error, "index": i }),
        None => serde_json::json!({ "error": f.error }),
    };
    reply(state, status, &body)
}

async fn blocking<T: Send + 'static>(
    state: &AppState,
    work: impl FnOnce(std::sync::Arc<dyn ShareControl>) -> Result<T, Failure> + Send + 'static,
    ok: impl FnOnce(&AppState, T) -> Response,
) -> Response {
    let Some(control) = state.share() else {
        return crate::ingress::not_found();
    };
    match tokio::task::spawn_blocking(move || work(control)).await {
        Ok(Ok(v)) => ok(state, v),
        Ok(Err(f)) => failure(state, &f),
        Err(_) => crate::api::server_error(),
    }
}

/// `GET /api/meetings/{id}/share/draft`.
pub async fn draft(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    blocking(
        &state,
        move |c| c.draft(&id),
        |s, d| reply(s, StatusCode::OK, &d),
    )
    .await
}

/// `POST /api/meetings/{id}/share`, real or dry run.
pub async fn send(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Result<axum::Json<SendBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(axum::Json(body)) = body else {
        return failure(&state, &Failure::new(400, "bad_request"));
    };
    if body.dry_run {
        return blocking(
            &state,
            move |c| c.dry_run(&id, &body),
            |s, d| reply(s, StatusCode::OK, &d),
        )
        .await;
    }
    blocking(
        &state,
        move |c| c.send(&id, &body),
        |s, (sent, duplicate)| {
            let status = if duplicate {
                StatusCode::CONFLICT
            } else {
                StatusCode::OK
            };
            reply(s, status, &sent)
        },
    )
    .await
}

/// `GET /api/meetings/{id}/shares`.
pub async fn history(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    blocking(
        &state,
        move |c| c.history(&id),
        |s, h| reply(s, StatusCode::OK, &h),
    )
    .await
}

/// `GET /api/meetings/{id}/summary/current`.
pub async fn summary_current(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    blocking(
        &state,
        move |c| c.summary_current(&id),
        |s, v| reply(s, StatusCode::OK, &v),
    )
    .await
}

/// `POST /api/settings/mail-account`.
pub async fn mail_account(
    State(state): State<AppState>,
    body: Result<axum::Json<MailAccount>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(axum::Json(account)) = body else {
        return failure(&state, &Failure::new(400, "bad_request"));
    };
    blocking(
        &state,
        move |c| c.set_mail_account(&account),
        |s, ()| reply(s, StatusCode::OK, &serde_json::json!({ "ok": true })),
    )
    .await
}

/// The suggest query string.
#[derive(Debug, Deserialize)]
pub struct SuggestQuery {
    /// What was typed.
    #[serde(default)]
    pub q: String,
}

/// `GET /api/meetings/{id}/contacts/suggest?q=`.
pub async fn suggest(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<SuggestQuery>,
) -> Response {
    blocking(
        &state,
        move |c| Ok(c.suggest(&id, &query.q)),
        |s, v| reply(s, StatusCode::OK, &v),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_send_body_refuses_unknown_fields_and_defaults_the_optional_ones() {
        let ok: SendBody = serde_json::from_str(
            r#"{"client_token":"t","to":["a@b.co"],"subject":"s","body":"b",
                "include":{"summary":true,"transcript":false,"notes":false}}"#,
        )
        .unwrap();
        assert!(!ok.dry_run);
        assert_eq!(ok.summary_id, None);
        assert!(
            serde_json::from_str::<SendBody>(
                r#"{"client_token":"t","to":[],"subject":"s","body":"b","cc":["x@y.z"],
                "include":{"summary":true,"transcript":false,"notes":false}}"#,
            )
            .is_err()
        );
    }

    #[test]
    fn suggestions_omit_absent_fields() {
        let s = Suggestions {
            items: vec![Suggestion {
                address: "a@b.co".into(),
                name: None,
                source: "shared",
            }],
            google_error: None,
        };
        assert_eq!(
            serde_json::to_string(&s).unwrap(),
            r#"{"items":[{"address":"a@b.co","source":"shared"}]}"#
        );
    }
}
