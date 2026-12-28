//! Explicit model provisioning. The web layer never reads weights or credentials.
use serde::{Deserialize, Serialize};
/// Pinned model metadata; availability is only a file check, not native readiness.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Model {
    /// Catalog name accepted by setup and transcription settings.
    pub name: String,
    /// Language and quantization facts, not an accuracy recommendation.
    pub description: String,
    /// Exact expected artifact size.
    pub bytes: u64,
    /// Lowercase SHA-256 of the published bytes.
    pub sha256: String,
    /// Immutable publisher revision.
    pub revision: String,
    /// Artifact license identifier.
    pub license: String,
    /// Pinned publisher model card containing the license.
    pub license_url: String,
    /// An ordinary file exists; this does not claim verification or readiness.
    pub present: bool,
}
/// An owned setup job's state, retained across browser navigation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// No setup has run in this daemon.
    Idle,
    /// Inspecting existing installed bytes.
    Checking,
    /// Streaming download or import into a separate partial file.
    Transferring,
    /// Comparing size and checksum.
    Verifying,
    /// Publication has started; cancellation is no longer admitted.
    Installing,
    /// File verification succeeded; native readiness remains separate.
    Verified,
    /// Cancellation requested, but IO or source destruction still owns the job.
    Stopping,
    /// Cancellation finished and admission has been released.
    Cancelled,
    /// Setup failed and can be retried explicitly.
    Failed,
}
/// No model contents, audio or credentials are returned.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    /// Unique job identity across daemon restarts; empty means no job.
    pub id: String,
    /// Catalog name for this job.
    pub model: Option<String>,
    /// Whether the job provisions a summary package.
    #[serde(default)]
    pub summary: bool,
    /// Current work stage.
    pub phase: Phase,
    /// Actual bytes transferred or verified.
    pub bytes: u64,
    /// Pinned expected size.
    pub total: u64,
    /// Retry remains excluded until all owned IO and teardown returns.
    pub worker_running: bool,
    /// Actionable setup result or refusal, never model contents.
    pub message: Option<String>,
}
impl Default for Job {
    fn default() -> Self {
        Self {
            id: String::new(),
            model: None,
            summary: false,
            phase: Phase::Idle,
            bytes: 0,
            total: 0,
            worker_running: false,
            message: None,
        }
    }
}
/// Metadata for a Download confirmation. Computing a plan performs no I/O.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SummaryPackage {
    /// Pinned catalog model selection.
    pub model_id: String,
    /// Content identity used to fence a stale Download confirmation.
    pub bundle_sha256: String,
    /// User-facing model label.
    pub model: String,
    /// Weight quantization.
    pub quantization: String,
    /// Model license.
    pub model_license: String,
    /// Pinned llama.cpp release tag.
    pub runtime_version: String,
    /// Runtime license.
    pub runtime_license: String,
    /// Exact public URLs for the runtime archive and model artifacts.
    pub sources: Vec<String>,
    /// Total bytes for a fresh download.
    pub download_bytes: u64,
    /// Free space required for a fresh download including unpack and reserve.
    pub required_free_bytes: u64,
    /// Final verified package path.
    pub destination: std::path::PathBuf,
    /// Whether the package is on this Mac. Installed is not loaded: a model is
    /// loaded for a summary and released after it.
    #[serde(default)]
    pub installed: bool,
    /// Whether this Mac could run it now.
    #[serde(default)]
    pub fit: Fit,
    /// Memory it needs at least: the weights and room to work.
    #[serde(default)]
    pub required_memory_bytes: u64,
    /// The most text it reads at once, in tokens, with its answer.
    #[serde(default)]
    pub context_tokens: usize,
    /// The longest answer, in tokens.
    #[serde(default)]
    pub output_tokens: usize,
}

/// Whether a model fits this Mac. Worked out from its size, never from having
/// run it here, so there is no "verified" to report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fit {
    /// Not known: this Mac's memory could not be read, or is short right now.
    #[default]
    Unknown,
    /// The estimate is within what is free now.
    Estimated,
    /// It would fit this Mac, but not beside what is running now.
    NotNow,
    /// More than this Mac may give a model, whatever else is running.
    TooLarge,
    /// The memory fits and the free disk space does not.
    NoDiskSpace,
}

/// What this Mac has for an on-device summary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryHost {
    /// Installed memory.
    pub physical_bytes: Option<u64>,
    /// Memory free now, as macOS reports it.
    pub available_bytes: Option<u64>,
    /// What a model may use now, after the reserve for everything else.
    pub budget_bytes: Option<u64>,
    /// Free space where models are kept.
    pub disk_bytes: Option<u64>,
    /// macOS version.
    pub macos_version: Option<String>,
    /// Why no model can run now, when none can.
    pub refusal: Option<String>,
    /// The model that has passed the quality checks and suits this Mac best.
    pub recommended: Option<String>,
}

/// Catalog plus the current or most recent job.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Status {
    /// Known pinned artifacts with lightweight file availability.
    pub models: Vec<Model>,
    /// Public local-summary package plans supported on this platform.
    #[serde(default)]
    pub summary_models: Vec<SummaryPackage>,
    /// This Mac, for choosing among them. Absent where none can run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_host: Option<SummaryHost>,
    /// Current daemon-owned job, including terminal outcomes.
    pub job: Job,
}
/// Source access is permitted only after an explicit authenticated action.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "source", rename_all = "lowercase", deny_unknown_fields)]
pub enum Request {
    /// Explicitly download catalog bytes over HTTPS.
    Download {
        /// Known catalog name.
        model: String,
    },
    /// Explicitly download the pinned summary model and its owned runtime.
    #[serde(rename = "summary_download")]
    SummaryDownload {
        /// Known local-summary model ID.
        model: String,
        /// Exact package previewed when the user clicked Download.
        bundle_sha256: String,
    },
    /// Copy and verify bytes already available locally.
    Import {
        /// Known catalog name.
        model: String,
        /// Absolute local input path, including cache symlinks.
        path: String,
    },
}
impl Request {
    /// Requested catalog name; validation belongs to the daemon.
    pub fn model(&self) -> &str {
        match self {
            Self::Download { model }
            | Self::SummaryDownload { model, .. }
            | Self::Import { model, .. } => model,
        }
    }
}
/// Stale tabs cannot cancel a replacement job.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cancel {
    /// Identity observed by the requesting tab.
    pub job_id: String,
}
/// Owned daemon work, independent of HTTP request lifetimes.
pub trait ModelSetupControl: std::fmt::Debug + Send + Sync {
    /// Inspect metadata without downloading, loading a model or reading keys.
    fn read(&self) -> Status;
    /// Admit one owned job and return without waiting for transfer completion.
    fn start(&self, request: Request) -> Result<Status, String>;
    /// Fence publication if the same job has not entered atomic installation.
    fn cancel(&self, job_id: &str) -> Result<Status, String>;
}

pub(crate) async fn read(
    axum::extract::State(state): axum::extract::State<crate::AppState>,
) -> axum::response::Response {
    let Some(control) = state.model_setup() else {
        return crate::ingress::not_found();
    };
    match tokio::task::spawn_blocking(move || control.read()).await {
        Ok(status) => crate::api::json(&state, &status),
        Err(_) => crate::api::server_error(),
    }
}
pub(crate) async fn start(
    axum::extract::State(state): axum::extract::State<crate::AppState>,
    body: Result<axum::Json<Request>, axum::extract::rejection::JsonRejection>,
) -> axum::response::Response {
    let (Some(control), Ok(axum::Json(request))) = (state.model_setup(), body) else {
        return crate::ingress::not_found();
    };
    respond(
        &state,
        tokio::task::spawn_blocking(move || control.start(request)).await,
    )
}
pub(crate) async fn cancel(
    axum::extract::State(state): axum::extract::State<crate::AppState>,
    body: Result<axum::Json<Cancel>, axum::extract::rejection::JsonRejection>,
) -> axum::response::Response {
    let (Some(control), Ok(axum::Json(request))) = (state.model_setup(), body) else {
        return crate::ingress::not_found();
    };
    respond(
        &state,
        tokio::task::spawn_blocking(move || control.cancel(&request.job_id)).await,
    )
}
fn respond(
    state: &crate::AppState,
    result: Result<Result<Status, String>, tokio::task::JoinError>,
) -> axum::response::Response {
    match result {
        Ok(Ok(status)) => crate::api::json(state, &status),
        Ok(Err(error)) => {
            let mut response = crate::api::json(state, &serde_json::json!({"error":error}));
            *response.status_mut() = axum::http::StatusCode::CONFLICT;
            response
        }
        Err(_) => crate::api::server_error(),
    }
}
