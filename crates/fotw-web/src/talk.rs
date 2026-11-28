//! Talk to this meeting (#372 D12): open a Claude Code or Codex session in
//! Terminal, pointed at one meeting through `fotwd mcp`.
//!
//! The HTTP side only validates and maps codes. Everything that touches the
//! filesystem, the bundle or `osascript` is the daemon's [`TalkControl`].

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::Response;
use serde::{Deserialize, Serialize};

use crate::assets::apply_security_headers;
use crate::state::AppState;

/// Which CLI to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TalkClient {
    /// Claude Code (`claude`).
    Claude,
    /// Codex CLI (`codex`).
    Codex,
}

impl TalkClient {
    /// The value `fotwd mcp --client` records as the summary's model.
    #[must_use]
    pub const fn mcp_client(self) -> &'static str {
        match self {
            Self::Claude => "claude-code",
            Self::Codex => "codex",
        }
    }

    /// The word `talk.sh` switches on.
    #[must_use]
    pub const fn script_arg(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
}

/// Why a launch did not happen. Codes only: no variant carries a path, a
/// command line or `osascript` output (#372 D10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TalkError {
    /// No meeting with that id.
    NotFound,
    /// The daemon is not running from an `.app` bundle, so the MCP child
    /// would present a different keychain identity.
    NotBundled,
    /// A path the launcher must quote contains `'`, `"`, `\` or a control
    /// character.
    UnsupportedPath,
    /// macOS refused to let FlyOnTheWall control Terminal (`-1743`).
    AutomationDenied,
    /// The workspace could not be written, or `osascript` failed or hung.
    LaunchFailed,
}

impl TalkError {
    /// The stable code the UI keys its message on.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::NotBundled => "not_bundled",
            Self::UnsupportedPath => "unsupported_path",
            Self::AutomationDenied => "automation_denied",
            Self::LaunchFailed => "launch_failed",
        }
    }

    const fn status(self) -> StatusCode {
        match self {
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::NotBundled => StatusCode::CONFLICT,
            Self::UnsupportedPath => StatusCode::BAD_REQUEST,
            Self::AutomationDenied | Self::LaunchFailed => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

/// The daemon seam: write the workspace and ask Terminal to run the session.
pub trait TalkControl: std::fmt::Debug + Send + Sync {
    /// Launch `client` for the meeting. The id is already validated.
    ///
    /// # Errors
    ///
    /// A [`TalkError`] code.
    fn launch(&self, meeting_id: &str, client: TalkClient) -> Result<(), TalkError>;
}

/// The strict UUID shape every stored meeting id has (`new_id()`, UUIDv7).
/// The id reaches a shell as an argument, so nothing looser is accepted.
#[must_use]
pub fn valid_meeting_id(id: &str) -> bool {
    let b = id.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, &c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_digit() || (b'a'..=b'f').contains(&c),
        })
}

/// The request body.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TalkRequest {
    /// Which CLI to start.
    pub client: TalkClient,
}

/// `POST /api/meetings/{id}/talk {"client": "claude" | "codex"}`.
pub async fn post(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Result<axum::Json<TalkRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Some(control) = state.talk() else {
        return crate::ingress::not_found();
    };
    let Ok(axum::Json(req)) = body else {
        return reply(&state, StatusCode::BAD_REQUEST, Some("bad_request"));
    };
    if !valid_meeting_id(&id) {
        return reply(&state, StatusCode::BAD_REQUEST, Some("bad_request"));
    }
    match tokio::task::spawn_blocking(move || control.launch(&id, req.client)).await {
        Ok(Ok(())) => reply(&state, StatusCode::OK, None),
        Ok(Err(e)) => reply(&state, e.status(), Some(e.code())),
        Err(_) => crate::api::server_error(),
    }
}

fn reply(state: &AppState, status: StatusCode, error: Option<&str>) -> Response {
    let body = match error {
        None => serde_json::json!({ "ok": true }),
        Some(code) => serde_json::json!({ "error": code }),
    };
    let mut response = Response::builder()
        .status(status)
        .body(Body::from(body.to_string()))
        .expect("a JSON response is always constructible");
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    apply_security_headers(headers, state.csp());
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_strict_uuid_shape_is_a_meeting_id() {
        assert!(valid_meeting_id("01a2146d-2a43-7883-b2fe-38acf527d727"));
        for bad in [
            "",
            "m1",
            "------------------------------------",
            "01A2146D-2A43-7883-B2FE-38ACF527D727",
            "01a2146d-2a43-7883-b2fe-38acf527d72",
            "01a2146d-2a43-7883-b2fe-38acf527d727x",
            "01a2146d 2a43-7883-b2fe-38acf527d727",
            "01a2146d-2a43-7883-b2fe-38acf527d7;7",
            "$(rm -rf)-2a43-7883-b2fe-38acf527d727",
        ] {
            assert!(!valid_meeting_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_route_value_maps_to_the_recorded_client() {
        assert_eq!(TalkClient::Claude.mcp_client(), "claude-code");
        assert_eq!(TalkClient::Codex.mcp_client(), "codex");
        let c: TalkClient = serde_json::from_str(r#""claude""#).unwrap();
        assert_eq!(c, TalkClient::Claude);
        assert!(serde_json::from_str::<TalkClient>(r#""cursor""#).is_err());
    }

    #[test]
    fn codes_and_statuses_are_stable() {
        assert_eq!(TalkError::NotFound.status(), StatusCode::NOT_FOUND);
        assert_eq!(TalkError::NotBundled.status(), StatusCode::CONFLICT);
        assert_eq!(TalkError::UnsupportedPath.status(), StatusCode::BAD_REQUEST);
        assert_eq!(TalkError::AutomationDenied.code(), "automation_denied");
        assert_eq!(
            TalkError::LaunchFailed.status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
}
