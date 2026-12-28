//! Turning a stored transcript into an augmented document.
//!
//! Runs entirely off what is already in the library: the transcript is an
//! immutable artifact and the summary is a **derived, versioned** one (§8.9).
//! So regenerating with a different model or template costs zero STT spend and
//! never touches the audio — which is exactly why the schema keeps summaries
//! as append-only rows rather than a mutable column on the meeting.

use std::sync::{Arc, Mutex};

use fotw_secrets::KeyStore;
use fotw_store::{Db, NewSummary};
use fotw_stt::{Source, TimestampSource, TranscriptSegment};
use fotw_summarize::coverage::{LOW_GROUNDING_BANNER, LOW_GROUNDING_THRESHOLD};
use fotw_summarize::document::TranscriptDocument;
use fotw_summarize::pipeline::{Pipeline, PipelineConfig, SummaryOutcome, Warning};
use fotw_summarize::template::{Template, TemplateSet};
use fotw_summarize::title;
use fotw_summarize::{AnthropicAdapter, LlmAdapter, Preset};

use crate::summary_checkpoint::Checkpointed;
use crate::summary_guard::{GuardedAdapter, PolicyStamp, changed};
use crate::transport::AllowlistedTransport;

/// How long one CLI call may take. Generous — a long meeting is a long
/// prompt — and finite, because a hung CLI must not become a meeting whose
/// enrichment never finishes.
const CLI_DEADLINE: std::time::Duration = std::time::Duration::from_secs(300);

/// How long the *title* call may take — deliberately not [`CLI_DEADLINE`].
///
/// It is 64 output tokens over an 8 KiB head of transcript, and the whole
/// reason it is its own call is that it answers in seconds where the summary
/// takes minutes (#76). Enrichment no longer holds the recorder's slot (#77),
/// so a hang here cannot block Start any more — but five minutes spent waiting
/// for a one-line answer is still five minutes of an untitled meeting, and the
/// GitHub export now waits behind the same pass.
const TITLE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(45);

/// What a summarisation run produced.
#[derive(Debug)]
pub struct SummarizeOutcome {
    /// The stored summary's version number.
    pub version: i64,
    /// The generated markdown.
    pub markdown: String,
    /// Fraction of substantive claims carrying a citation.
    pub coverage: f64,
    /// Extracted items that survived the evidence validator.
    pub kept_items: usize,
    /// Extracted items dropped because their evidence did not check out.
    pub dropped_items: usize,
    /// What the user should be told, already worded for a human.
    pub warnings: Vec<String>,
}

/// A parsed template, optionally bound to the meeting inputs used to select it.
pub struct SelectedTemplate<'a> {
    template: &'a Template,
    title_inputs: Option<fotw_store::SettingVersion>,
}

impl<'a> SelectedTemplate<'a> {
    /// Match the meeting title under an input observation taken before reading it.
    ///
    /// # Errors
    /// The meeting or its input observation could not be read.
    pub fn for_title(
        db: &mut Db,
        meeting_id: &str,
        templates: &'a TemplateSet,
    ) -> fotw_store::Result<Option<Self>> {
        let inputs = db
            .setting_version(crate::engine::SETTINGS_KEY)?
            .with_meeting_inputs(db, meeting_id)?;
        let title = db.meetings().get(meeting_id)?.title;
        Ok(templates.for_event_title(&title).map(|template| Self {
            template,
            title_inputs: Some(inputs),
        }))
    }

    /// The same selection for a second use.
    fn again(&self) -> Self {
        Self {
            template: self.template,
            title_inputs: self.title_inputs.clone(),
        }
    }

    /// The parsed template selected for this run.
    #[must_use]
    pub fn template(&self) -> &'a Template {
        self.template
    }
}

impl<'a> From<&'a Template> for SelectedTemplate<'a> {
    fn from(template: &'a Template) -> Self {
        Self {
            template,
            title_inputs: None,
        }
    }
}

/// Errors from a summarisation run.
#[derive(Debug, thiserror::Error)]
pub enum SummarizeRunError {
    /// The meeting has no transcript to summarise.
    #[error("meeting {0} has no transcript yet")]
    NoTranscript(String),
    /// No engine is configured — neither an API key nor an enabled CLI.
    #[error(
        "no summary engine is ready — choose a destination in the Summaries \
         settings or use `fotwd engine`. Local-only may still require model \
         setup. The transcript is unchanged and can be summarised later."
    )]
    NoKey,
    /// Local-only is selected and its pinned package is unavailable.
    #[error("{}", crate::engine::LOCAL_SETUP_REQUIRED)]
    LocalSetupRequired,
    /// The engine answered the title call with something that is not a title
    /// (#76). Its own outcome, not a decode failure: the bytes parsed fine and
    /// the sanitizer refused what was in them.
    #[error("the engine's reply was not a usable title")]
    NotATitle,
    /// A recording started, so an on-device summary stopped to leave the Mac
    /// to it. What it had finished is kept, and the hourly pass resumes it.
    #[error("paused while a recording is in progress; it continues afterwards")]
    Deferred,
    /// An on-device summary reached its configuration's time limit. `resumes`
    /// is whether it finished any part, which a later run then starts from.
    #[error("the on-device summary reached its time limit{}", if *resumes { "; it continues from the parts it finished" } else { " before it finished any part. Try a smaller model" })]
    OutOfTime {
        /// Whether running it again gets further.
        resumes: bool,
    },
    /// The store failed.
    #[error("store: {0}")]
    Store(#[from] fotw_store::StoreError),
    /// The provider or the pipeline failed.
    #[error("summarize: {0}")]
    Pipeline(#[from] fotw_summarize::SummarizeError),
}

/// The stored transcript for a meeting, reconstructed for the summariser.
///
/// # Errors
///
/// [`SummarizeRunError::NoTranscript`] when the meeting has none, or whatever
/// the store failed with.
pub(crate) fn stored_segments(
    db: &mut Db,
    meeting_id: &str,
) -> Result<Vec<TranscriptSegment>, SummarizeRunError> {
    let Some(transcript_id) = crate::persist::primary_transcript_id(db, meeting_id) else {
        return Err(SummarizeRunError::NoTranscript(meeting_id.to_owned()));
    };
    Ok(load_segments(db, meeting_id, &transcript_id)?)
}

/// Summarise a stored meeting, resolving the engine and using the daemon's
/// real, allowlisted transport.
///
/// The entry point for `fotwd summarize <id>`, which arrives holding a
/// keystore and no engine. Enrichment has already resolved one and calls
/// [`summarize_meeting_on`] instead (#87).
///
/// # Errors
///
/// [`SummarizeRunError::NoKey`] when nothing is configured, plus whatever
/// [`summarize_meeting_on`] failed with.
pub async fn summarize_meeting<'a>(
    db: &mut Db,
    store: &dyn KeyStore,
    meeting_id: &str,
    template: impl Into<SelectedTemplate<'a>>,
) -> Result<SummarizeOutcome, SummarizeRunError> {
    let engine = summary_engine(db, store)?;
    // Human-started, so it may supersede a summary steered in an agent
    // session (#372 D11). Enrichment goes through [`summarize_meeting_on`],
    // which yields to one instead.
    let transport = Arc::new(AllowlistedTransport::new());
    summarize_meeting_inner(
        db,
        &engine,
        meeting_id,
        template,
        transport,
        Origin::Explicit,
    )
    .await
}

fn summary_engine(
    db: &Db,
    store: &dyn KeyStore,
) -> Result<crate::engine::Engine, SummarizeRunError> {
    crate::engine::resolve_engine(store, db).ok_or_else(|| {
        if crate::engine::SummarizeSettings::read(db).policy
            == Some(fotw_web::SummaryPolicy::LocalOnly)
        {
            SummarizeRunError::LocalSetupRequired
        } else {
            SummarizeRunError::NoKey
        }
    })
}

/// Whether something is recording into this library's folder now.
pub(crate) fn recording_now(db: &Db) -> bool {
    RecordingGate::new(db.path()).recording()
}

/// Whether a recording has started since an on-device summary did.
///
/// Looks at the sessions on disk, as the hourly pass does, so a recording from
/// the command line counts too. At most once a second: the caller asks ten
/// times that often, and each look reads the sessions folder.
pub(crate) struct RecordingGate {
    sessions: Option<std::path::PathBuf>,
    looked: Mutex<Option<std::time::Instant>>,
    stopped: std::sync::atomic::AtomicBool,
}

impl RecordingGate {
    /// A gate over the library at `database`; one that never closes for `None`.
    pub(crate) fn new(database: Option<&std::path::Path>) -> Self {
        Self {
            sessions: database
                .and_then(std::path::Path::parent)
                .map(crate::retention::sessions_dir),
            looked: Mutex::new(None),
            stopped: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Once true, always true: this run is over.
    pub(crate) fn recording(&self) -> bool {
        use std::sync::atomic::Ordering;
        let Some(sessions) = &self.sessions else {
            return false;
        };
        if self.stopped() {
            return true;
        }
        let Ok(mut looked) = self.looked.lock() else {
            return false;
        };
        if looked.is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(1)) {
            return false;
        }
        *looked = Some(std::time::Instant::now());
        let now = u64::try_from(fotw_store::now_ms()).unwrap_or(0);
        let recording = crate::retention::recording_in_flight(sessions, now);
        self.stopped.store(recording, Ordering::Release);
        recording
    }

    fn stopped(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// Who started a summarize run, which decides whether its result may replace
/// a summary steered in an agent session (#372 D11).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Origin {
    /// Enrichment, backfill, tests: yields to a steered summary.
    Generated,
    /// `fotwd summarize <id>`: the user asked for it, so it may supersede.
    Explicit,
}

/// What a run will cost, or why that could not be counted.
pub type Estimate = Result<fotw_web::documents::CostEstimate, SummarizeRunError>;

/// What `fotwd summarize <id>` did, beyond the summary itself.
#[derive(Debug)]
pub struct ManualSummary {
    /// The run's outcome, exactly as [`summarize_meeting`] returns it.
    pub outcome: SummarizeOutcome,
    /// Why the meeting's `enrich_status` was not set to `ok`, when it was not:
    /// a newer pass owns it now (#335), or the store refused the write. The
    /// summary itself is stored either way.
    pub status_problem: Option<String>,
}

/// [`summarize_meeting`], taking part in #335's newest-pass-owns-status rule.
///
/// The manual retry claims the meeting's status before its engine runs, the
/// same as the daemon's pass does, so a daemon pass that was already in
/// flight and fails after this succeeds cannot mark the repaired meeting
/// `failed` again. On success it records `ok` only while it is still the
/// newest claim. On failure it records nothing — the one-way rule #89 set for
/// this command: it can move a meeting out of `failed`, never into it.
///
/// # Errors
///
/// Whatever [`summarize_meeting`] failed with.
pub async fn summarize_meeting_manually<'a>(
    db: &mut Db,
    store: &dyn KeyStore,
    meeting_id: &str,
    template: impl Into<SelectedTemplate<'a>>,
    on_estimate: impl FnOnce(&Estimate),
) -> Result<ManualSummary, SummarizeRunError> {
    let pass = db.meetings().begin_enrich_pass(meeting_id);
    let template = template.into();
    let engine = summary_engine(db, store)?;
    let transport = Arc::new(AllowlistedTransport::new());
    if let Some(estimate) = estimate_summary(
        db,
        &engine,
        meeting_id,
        template.again(),
        Arc::clone(&transport),
    )
    .await
    .transpose()
    {
        on_estimate(&estimate);
    }
    let outcome = summarize_meeting_inner(
        db,
        &engine,
        meeting_id,
        template,
        transport,
        Origin::Explicit,
    )
    .await?;
    let status_problem = match pass {
        Err(e) => Some(format!(
            "the summary was stored, but its status was not: {e}"
        )),
        Ok(pass) => match db
            .meetings()
            .set_enrich_report_if_newest(meeting_id, &pass, "ok", None)
        {
            Ok(true) => None,
            Ok(false) => Some(
                "the summary was stored; a newer pass owns this meeting's status, so it was \
                 left as that pass recorded it"
                    .to_owned(),
            ),
            Err(e) => Some(format!(
                "the summary was stored, but its status was not: {e}"
            )),
        },
    };
    Ok(ManualSummary {
        outcome,
        status_problem,
    })
}

/// [`summarize_meeting`] on an engine the caller already resolved.
///
/// The engine is an argument rather than something to go and find, because
/// finding it is not free: on the Anthropic arm it is a keychain read, through
/// a store whose 5-second timeout exists because keychain reads can block and
/// whose ACL prompts are #53. Enrichment used to pay for three of them per
/// meeting — its own report, the title call and this one — for an answer that
/// cannot sensibly change inside one pass (#87).
///
/// # Errors
///
/// [`SummarizeRunError::NoTranscript`] with nothing to summarise, and whatever
/// the store or the pipeline failed with.
pub async fn summarize_meeting_on<'a>(
    db: &mut Db,
    engine: &crate::engine::Engine,
    meeting_id: &str,
    template: impl Into<SelectedTemplate<'a>>,
) -> Result<SummarizeOutcome, SummarizeRunError> {
    let transport = Arc::new(AllowlistedTransport::new());
    summarize_meeting_with(db, engine, meeting_id, template, transport).await
}

/// [`summarize_meeting_on`] over an injected transport.
///
/// Split out so the glue between the database and the pipeline — loading
/// segments, rebuilding the document, versioning the result — is testable
/// without a network or a key. That glue is where the seams are, and it is
/// exactly what the pipeline's own 157 tests cannot reach.
///
/// # Errors
///
/// As [`summarize_meeting_on`].
pub async fn summarize_meeting_with<'a, T>(
    db: &mut Db,
    engine: &crate::engine::Engine,
    meeting_id: &str,
    template: impl Into<SelectedTemplate<'a>>,
    transport: Arc<T>,
) -> Result<SummarizeOutcome, SummarizeRunError>
where
    T: fotw_summarize::transport::HttpTransport + 'static,
{
    summarize_meeting_inner(
        db,
        engine,
        meeting_id,
        template,
        transport,
        Origin::Generated,
    )
    .await
}

/// What a summary is written from, with the user's corrections applied.
struct RunInputs {
    transcript_id: String,
    document: TranscriptDocument,
    notes: String,
    anchors: Vec<fotw_summarize::note_context::Anchor>,
    duration_ms: u64,
    invitees: Vec<String>,
    invitee_warning: Option<String>,
    epochs: Vec<fotw_summarize::speech_context::Epoch>,
}

impl RunInputs {
    fn config(&self, template: &Template) -> PipelineConfig {
        PipelineConfig {
            speech_context: Some(fotw_summarize::speech_context::SpeechContext::new(
                self.epochs.clone(),
            )),
            template_body: template.prompt_body(),
            invitees: self.invitees.clone(),
            ..PipelineConfig::default()
        }
    }
}

fn run_inputs(db: &mut Db, meeting_id: &str) -> Result<RunInputs, SummarizeRunError> {
    let Some(transcript_id) = crate::persist::primary_transcript_id(db, meeting_id) else {
        return Err(SummarizeRunError::NoTranscript(meeting_id.to_owned()));
    };

    let mut segments = load_segments(db, meeting_id, &transcript_id)?;
    if segments.is_empty() {
        return Err(SummarizeRunError::NoTranscript(meeting_id.to_owned()));
    }
    // The user's typed notes, if any. They are a *saliency signal*, not just
    // another input: the prompt contract treats each line as a pointer to
    // expand from the transcript, never as a claim to accept (§8.3).
    let mut notes = db.note_document(meeting_id)?;
    let (invitees, invitee_warning) = crate::invitees::summary_inputs(db, meeting_id);
    let redactions = if invitees.is_empty() {
        crate::invitees::redactions(db, meeting_id)
    } else {
        Vec::new()
    };
    let redact = |text: &str| fotw_web::documents::corrected_names(text, &redactions);
    if !redactions.is_empty() {
        for segment in &mut segments {
            segment.text = redact(&segment.text);
            segment.speaker = segment.speaker.as_deref().map(redact);
        }
        notes.body_md = redact(&notes.body_md);
    }
    let anchors: Vec<fotw_summarize::note_context::Anchor> = notes
        .anchors
        .iter()
        .map(|a| {
            let invalid = || {
                fotw_store::StoreError::InvalidArgument("invalid note anchor clock or index".into())
            };
            Ok(fotw_summarize::note_context::Anchor {
                id: a.id.clone(),
                block_idx: usize::try_from(a.block_idx).map_err(|_| invalid())?,
                text: redact(&a.block_text),
                typed_at_ms: u64::try_from(a.typed_at_ms).map_err(|_| invalid())?,
            })
        })
        .collect::<Result<_, fotw_store::StoreError>>()?;
    let duration_ms = db
        .meetings()
        .get(meeting_id)?
        .duration_ms
        .and_then(|d| u64::try_from(d).ok())
        .unwrap_or_else(|| segments.iter().map(|s| s.end_ms).max().unwrap_or(0));

    let history = db.speech_provenance(meeting_id)?;
    let epochs = history
        .into_iter()
        .map(|epoch| {
            let source = match epoch.source.as_str() {
                "system" => fotw_stt::Source::System,
                "mic" => fotw_stt::Source::Mic,
                _ => {
                    return Err(fotw_store::StoreError::InvalidArgument(
                        "invalid speech source".into(),
                    ));
                }
            };
            let capability = |key| {
                epoch
                    .capabilities
                    .get(key)
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
            };
            Ok(fotw_summarize::speech_context::Epoch {
                source,
                epoch: epoch.epoch,
                from_sample: epoch.from_sample,
                through_sample: epoch.through_sample,
                word_timestamps: capability("wordTimestamps"),
                diarization: capability("diarization"),
                provider: epoch.provider,
                model: epoch.model,
                revision: epoch.revision,
                reason: epoch.reason,
            })
        })
        .collect::<Result<Vec<_>, fotw_store::StoreError>>()?;
    Ok(RunInputs {
        transcript_id,
        document: TranscriptDocument::from_segments(&segments),
        notes: notes.body_md,
        anchors,
        duration_ms,
        invitees,
        invitee_warning,
        epochs,
    })
}

/// The template of a run, refused if the title it was matched on has changed.
fn admitted<'a>(
    template: impl Into<SelectedTemplate<'a>>,
    stamp: &PolicyStamp,
) -> Result<&'a Template, SummarizeRunError> {
    let SelectedTemplate {
        template,
        title_inputs,
    } = template.into();
    if title_inputs
        .as_ref()
        .is_some_and(|inputs| inputs != stamp.version())
    {
        return Err(changed().into());
    }
    Ok(template)
}

/// The prose and extraction models. Extraction is a low-difficulty task, so it
/// runs on the cheap tier while the prose call gets the better model (spec
/// 8.4's split).
fn api_models() -> (&'static str, &'static str) {
    (
        Preset::Balanced.prose_model().unwrap_or("claude-opus-5"),
        Preset::Cheap.prose_model().unwrap_or("claude-haiku-4-5"),
    )
}

/// Price the run that [`summarize_meeting_with`] would make, without making
/// it. The provider counts the exact requests; `None` when the engine is not
/// billed by the token.
///
/// # Errors
///
/// As [`summarize_meeting_on`], and whatever the counting endpoint answered.
pub async fn estimate_summary<'a, T>(
    db: &mut Db,
    engine: &crate::engine::Engine,
    meeting_id: &str,
    template: impl Into<SelectedTemplate<'a>>,
    transport: Arc<T>,
) -> Result<Option<fotw_web::documents::CostEstimate>, SummarizeRunError>
where
    T: fotw_summarize::transport::HttpTransport + 'static,
{
    let stamp = PolicyStamp::capture(db, engine, meeting_id)?;
    let template = admitted(template, &stamp)?;
    if !engine.billed_by_token() {
        return Ok(None);
    }
    let inputs = run_inputs(db, meeting_id)?;
    let (prose_model, extraction_model) = api_models();
    let built = engine_adapters(
        engine,
        &transport,
        prose_model,
        extraction_model,
        CLI_DEADLINE,
    )
    .await?;
    // What this library's own summaries came to, split as the calls usually
    // are; until there are some, a round guess.
    let typical = db
        .typical_summary_output(prose_model)?
        .map_or((2_000, 500), |tokens| (tokens * 4 / 5, tokens / 5));
    let sharing_names = !inputs.invitees.is_empty();
    let borrowed = Mutex::new(db);
    let check = || {
        let db = borrowed.lock().map_err(|_| changed())?;
        crate::invitees::check_egress(&db, sharing_names).map_err(|_| changed())?;
        stamp.check(&db)
    };
    let prose = GuardedAdapter::new(built.prose.as_ref(), &check);
    let extraction = GuardedAdapter::new(built.extraction.as_ref(), &check);
    let count = crate::spend::Count::default();
    let (prose, extraction) = (count.through(&prose), count.through(&extraction));
    let run = Pipeline::new(&prose, &extraction)
        .with_config(inputs.config(template))
        .run_with_anchors(
            &inputs.document,
            &inputs.notes,
            &inputs.anchors,
            inputs.duration_ms,
        )
        .await?;
    let mut estimate = count.estimate(typical, false);
    if run.map_reduced
        && let Some(estimate) = &mut estimate
    {
        // The merge call carries the parts' answers, which do not exist yet.
        estimate.max_cost_micros = None;
    }
    Ok(estimate)
}

async fn summarize_meeting_inner<'a, T>(
    db: &mut Db,
    engine: &crate::engine::Engine,
    meeting_id: &str,
    template: impl Into<SelectedTemplate<'a>>,
    transport: Arc<T>,
    origin: Origin,
) -> Result<SummarizeOutcome, SummarizeRunError>
where
    T: fotw_summarize::transport::HttpTransport + 'static,
{
    let mut meter = None;
    let outcome = summarize_metered(
        db, engine, meeting_id, template, transport, origin, &mut meter,
    )
    .await;
    if outcome.is_err()
        && let Some(meter) = meter
    {
        // Billed, and no summary row to say so.
        meter.record(db, meeting_id);
    }
    outcome
}

async fn summarize_metered<'a, T>(
    db: &mut Db,
    engine: &crate::engine::Engine,
    meeting_id: &str,
    template: impl Into<SelectedTemplate<'a>>,
    transport: Arc<T>,
    origin: Origin,
    meter: &mut Option<Arc<crate::spend::Meter>>,
) -> Result<SummarizeOutcome, SummarizeRunError>
where
    T: fotw_summarize::transport::HttpTransport + 'static,
{
    let stamp = PolicyStamp::capture(db, engine, meeting_id)?;
    let template = admitted(template, &stamp)?;
    let inputs = run_inputs(db, meeting_id)?;
    // Someone who asked for this summary by hand has chosen to run it now.
    let gate = RecordingGate::new(
        db.path()
            .filter(|_| engine.is_local() && origin == Origin::Generated),
    );
    let turn = crate::local_run::Turn::wait(engine, meeting_id).await;
    // A recording may have started while it waited.
    if gate.recording() {
        return Err(SummarizeRunError::Deferred);
    }
    // Two adapters. On the API they are two models. On the CLI both use the
    // subscription's own configured default: the plan's model choice belongs
    // to the user, and hardcoding a tier here would fight their settings.
    let (prose_model, extraction_model) = api_models();
    let built = engine_adapters(
        engine,
        &transport,
        prose_model,
        extraction_model,
        // A local call has its configuration's own limit.
        engine.job_deadline().unwrap_or(CLI_DEADLINE),
    )
    .await?;
    *meter = Some(Arc::clone(&built.meter));
    let (provider_name, recorded_model) = (built.provider, built.model.clone());

    let sharing_names = !inputs.invitees.is_empty();
    let outcome = {
        let borrowed = Mutex::new(&mut *db);
        let check = || {
            if gate.recording() {
                return Err(fotw_summarize::SummarizeError::Transport(
                    SummarizeRunError::Deferred.to_string(),
                ));
            }
            let db = borrowed.lock().map_err(|_| changed())?;
            crate::invitees::check_egress(&db, sharing_names).map_err(|_| changed())?;
            stamp.check(&db)
        };
        // Only a local run is worth resuming: it can take half an hour, where
        // a hosted one takes a minute and its answers belong to its bill.
        let kept_prose = Checkpointed::new(built.prose.as_ref(), &borrowed, meeting_id);
        let kept_extraction = Checkpointed::new(built.extraction.as_ref(), &borrowed, meeting_id);
        let (prose, extraction): (&dyn LlmAdapter, &dyn LlmAdapter) = if engine.is_local() {
            (&kept_prose, &kept_extraction)
        } else {
            (built.prose.as_ref(), built.extraction.as_ref())
        };
        let prose = GuardedAdapter::new(prose, &check);
        let extraction = GuardedAdapter::new(extraction, &check);
        // What crosses this seam is the template's rendered body: untrusted
        // text that `prompt::assemble` quarantines. Parsing it earlier (SUM-08)
        // bought a located error message, not trust.
        let progress = |completed, total| turn.step(completed, total);
        let pipeline = Pipeline::new(&prose, &extraction)
            .with_config(inputs.config(template))
            .with_progress(&progress);

        let run = pipeline.run_with_anchors(
            &inputs.document,
            &inputs.notes,
            &inputs.anchors,
            inputs.duration_ms,
        );
        let outcome = match engine.job_deadline() {
            Some(deadline) => tokio::time::timeout(deadline, run).await.ok(),
            None => Some(run.await),
        };
        turn.releasing();
        built.finish().await;
        let Some(outcome) = outcome else {
            return Err(SummarizeRunError::OutOfTime {
                resumes: kept_prose.kept_any() || kept_extraction.kept_any(),
            });
        };
        if let Err(error) = &outcome {
            kept_prose.failed(error);
            kept_extraction.failed(error);
        }
        if outcome.is_err() && gate.stopped() {
            return Err(SummarizeRunError::Deferred);
        }
        let outcome = outcome?;
        check()?;
        outcome
    };
    if engine.is_local()
        && outcome.warnings.iter().any(|warning| {
            matches!(
                warning,
                fotw_summarize::pipeline::Warning::ExtractionFailed { .. }
            )
        })
    {
        // The prose is still good; only the extraction is asked for again.
        let _ = db.clear_summary_checkpoints(meeting_id, crate::summary_checkpoint::EXTRACTION);
        return Err(fotw_summarize::SummarizeError::SchemaViolation(
            "Local action extraction failed. Try a shorter transcript or a different installed model. Any previous summary is preserved.".into(),
        ).into());
    }
    // Second guard behind the pipeline's own (#334), checked on what the
    // *model* wrote and before our admonitions are added: a warning banner
    // over nothing is still nothing, and storing it would make a blank
    // version the current one while reporting success.
    if outcome.markdown().trim().is_empty() {
        return Err(SummarizeRunError::Pipeline(
            fotw_summarize::SummarizeError::EmptyResponse,
        ));
    }
    let warnings = user_warnings(&outcome);

    // The admonitions ride in *our* rendered markdown, never in
    // `SummaryOutcome::blocks`: spec 8.6 keeps Call A's blocks unmodified, and
    // these are notes about the run rather than something the model wrote. It
    // needs no schema change — `body_md` already reaches the web view, the
    // export and FTS, so the note becomes searchable, which is fine.
    //
    // `body_md` is also what gets *shared*: it is the text the OKF and GitHub
    // exports carry out of the library. A grounding caveat that lived only in
    // the dashboard's chrome would be stripped by precisely the act spec 8.6's
    // banner asks the user to think twice about, which is why it goes in here
    // and above the prose rather than beside it in the UI.
    let mut markdown = String::new();
    for warning in warnings
        .iter()
        .filter(|w| w.placement == Placement::Leading)
    {
        markdown.push_str(&format!("> [!WARNING]\n> {}\n\n", warning.text));
    }
    // Our own notes above the document push its lines down.
    let first_line = markdown.matches('\n').count();
    let mut sources: Vec<fotw_store::LineSource> = fotw_summarize::coverage::line_sources(
        &outcome.blocks,
        &inputs.document,
        &fotw_summarize::coverage::CoverageConfig::default(),
    )
    .into_iter()
    .map(|source| fotw_store::LineSource {
        line: source.line + first_line,
        segments: source.segment_ids,
        claim: true,
        user_words: 0,
    })
    .collect();
    // An engine that cites nothing at all has not shown that its claims are
    // ungrounded, so nothing is marked.
    if sources.iter().all(|source| source.segments.is_empty()) {
        sources.clear();
    }
    let lines_written = outcome.markdown().matches('\n').count() + 1;
    markdown.push_str(&outcome.markdown());
    if engine.is_local() {
        append_local_extraction(&mut markdown, &outcome.validation.extraction);
        let dropped = outcome.validation.drop_count();
        if dropped > 0 {
            markdown.push_str(&format!(
                "\n\n> [!WARNING]\n> Omitted {dropped} candidate items with unverifiable evidence.\n"
            ));
        }
    }
    for warning in warnings
        .iter()
        .filter(|w| w.placement == Placement::Trailing)
    {
        markdown.push_str(&format!("\n\n> [!WARNING]\n> {}\n", warning.text));
    }
    // Flattened only now: the CLI's `warning :` lines and the enrich report's
    // problems are lists, and neither has an above or a below.
    let warnings: Vec<String> = warnings
        .into_iter()
        .map(|w| w.text)
        .chain(inputs.invitee_warning)
        .collect();

    let coverage = if outcome.coverage.total_claims == 0 {
        1.0
    } else {
        outcome.coverage.cited_claims as f64 / outcome.coverage.total_claims as f64
    };

    let lines = markdown.matches('\n').count();
    let corrections = crate::documents::name_corrections(db, meeting_id);
    markdown = fotw_web::documents::corrected_names(&markdown, &corrections);
    if markdown.matches('\n').count() == lines {
        let notes = fotw_web::documents::corrected_names(&inputs.notes, &corrections);
        let written = markdown.split('\n').enumerate();
        mark_user_words(
            &mut sources,
            written.skip(first_line).take(lines_written),
            &notes,
        );
    } else {
        sources.clear();
    }

    // Versioned, never overwritten. A user regenerating with a different
    // template must be able to compare, and losing the previous version to do
    // that would make the feature actively worse than not having it.
    let summary = NewSummary {
        transcript_id: Some(inputs.transcript_id),
        provider: provider_name.to_owned(),
        model: recorded_model.clone(),
        prompt_hash: outcome.prompt_hash.clone(),
        map_reduced: Some(outcome.map_reduced),
        body_md: markdown.clone(),
        coverage: Some(coverage),
        input_tokens: Some((outcome.usage_a.input_tokens + outcome.usage_b.input_tokens) as i64),
        output_tokens: Some((outcome.usage_a.output_tokens + outcome.usage_b.output_tokens) as i64),
        cost_micros: built.meter.micros(),
        sources: (!sources.is_empty()).then_some(sources),
        template_id: Some(template.slug.clone()),
        origin_device_id: "local".to_owned(),
    };
    let summary = match origin {
        Origin::Generated => {
            db.meetings()
                .insert_summary_if_setting(meeting_id, summary, stamp.version())?
        }
        Origin::Explicit => db.meetings().insert_summary_if_setting_over_agent(
            meeting_id,
            summary,
            stamp.version(),
        )?,
    };

    // Best effort: what is left only takes space, and goes with the meeting.
    let _ = db.clear_summary_checkpoints(meeting_id, "");

    Ok(SummarizeOutcome {
        version: summary.version,
        markdown,
        coverage,
        kept_items: outcome.validation.extraction.action_items.len(),
        dropped_items: outcome.validation.dropped.len(),
        warnings,
    })
}

/// Note on each line how much of it the user typed, keeping line order.
fn mark_user_words<'a>(
    sources: &mut Vec<fotw_store::LineSource>,
    lines: impl Iterator<Item = (usize, &'a str)>,
    notes: &str,
) {
    for (line, text) in lines {
        let user_words = fotw_summarize::coverage::user_words(text, notes);
        if user_words == 0 {
            continue;
        }
        match sources.binary_search_by_key(&line, |source| source.line) {
            Ok(at) => sources[at].user_words = user_words,
            Err(at) => sources.insert(
                at,
                fotw_store::LineSource {
                    line,
                    segments: Vec::new(),
                    claim: false,
                    user_words,
                },
            ),
        }
    }
}

fn append_local_extraction(markdown: &mut String, extraction: &fotw_summarize::schema::Extraction) {
    use std::fmt::Write as _;

    // Extracted values are meeting data. Keep them in their own list item and
    // prevent them from introducing Markdown links, HTML, or headings.
    fn inline(value: &str) -> String {
        let one_line = value.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut escaped = String::new();
        for c in one_line.chars() {
            if c.is_ascii_punctuation() {
                escaped.push('\\');
            }
            escaped.push(c);
        }
        escaped
    }

    if !extraction.decisions.is_empty() {
        markdown.push_str("\n\n## Extracted decisions\n");
        for decision in &extraction.decisions {
            let _ = writeln!(markdown, "- {}", inline(&decision.text));
        }
    }
    if !extraction.action_items.is_empty() {
        markdown.push_str("\n\n## Extracted action items\n");
        for item in &extraction.action_items {
            let _ = writeln!(
                markdown,
                "- {} (owner: {}, due: {})",
                inline(&item.text),
                inline(item.owner.as_deref().unwrap_or("unassigned")),
                inline(item.due.as_deref().unwrap_or("unspecified"))
            );
        }
    }
}

/// The adapters one engine provides, and what to record about a run on them.
///
/// Built by [`engine_adapters`] so the three-arm match over [`Engine`] lives in
/// one place: the title call (#76) needs the same construction with a
/// different deadline, and a second copy of it is a second place for the codex
/// read shield to be forgotten.
pub(crate) struct EngineAdapters {
    /// Call A's adapter, and the whole of the title call's.
    pub(crate) prose: Box<dyn fotw_summarize::adapter::LlmAdapter>,
    /// Call B's.
    extraction: Box<dyn fotw_summarize::adapter::LlmAdapter>,
    /// What the summary row records as its provider.
    provider: &'static str,
    /// What the summary row records as its model.
    pub(crate) model: String,
    /// What the calls through these adapters cost. Empty unless the engine is
    /// billed by the token.
    pub(crate) meter: Arc<crate::spend::Meter>,
    #[cfg(target_os = "macos")]
    local: Option<Arc<crate::local_summary::LocalAdapter>>,
}

impl EngineAdapters {
    pub(crate) async fn finish(&self) {
        #[cfg(target_os = "macos")]
        if let Some(adapter) = &self.local {
            // Keep a valid result even if cleanup cannot be confirmed here.
            // Native lease holders continue to block a replacement.
            let _ = adapter.shutdown().await;
        }
    }
}

/// Build both adapters for `engine`, giving any subprocess `deadline`.
///
/// On the API the two are two models — extraction is low-difficulty, so it
/// runs on the cheap tier (spec 8.4's split). On a CLI both share one runner
/// and the subscription's own configured default model: the plan's model
/// choice belongs to the user, and hardcoding a tier here would fight their
/// settings.
pub(crate) async fn engine_adapters<T>(
    engine: &crate::engine::Engine,
    transport: &Arc<T>,
    prose_model: &str,
    extraction_model: &str,
    deadline: std::time::Duration,
) -> Result<EngineAdapters, fotw_summarize::SummarizeError>
where
    T: fotw_summarize::transport::HttpTransport + 'static,
{
    let meter = Arc::new(crate::spend::Meter::default());
    Ok(match engine {
        #[cfg(target_os = "macos")]
        crate::engine::Engine::Local(local) => {
            #[cfg(test)]
            if let Some(adapter) = &local.fixture {
                return Ok(EngineAdapters {
                    prose: Box::new(crate::local_summary::SharedAdapter(Arc::clone(adapter))),
                    extraction: Box::new(crate::local_summary::SharedAdapter(Arc::clone(adapter))),
                    local: None,
                    provider: "local",
                    model: adapter.binding_id(),
                    meter,
                });
            }
            let mut config = local.config().clone();
            config.call_timeout_seconds =
                config.call_timeout_seconds.min(deadline.as_secs().max(1));
            crate::local_summary::selection::admit(&mut config)
                .map_err(fotw_summarize::SummarizeError::Transport)?;
            let adapter = crate::local_summary::LocalAdapter::launch(config)
                .await
                .map_err(fotw_summarize::SummarizeError::Transport)?;
            let model = adapter.binding_id();
            EngineAdapters {
                prose: Box::new(crate::local_summary::SharedAdapter(Arc::clone(&adapter))),
                extraction: Box::new(crate::local_summary::SharedAdapter(Arc::clone(&adapter))),
                local: Some(adapter),
                provider: "local",
                model,
                meter,
            }
        }
        crate::engine::Engine::Anthropic { key, .. } => EngineAdapters {
            prose: Box::new(crate::spend::Metered {
                inner: AnthropicAdapter::new(Arc::clone(transport), prose_model, key.expose()),
                meter: Arc::clone(&meter),
            }),
            extraction: Box::new(crate::spend::Metered {
                inner: AnthropicAdapter::new(Arc::clone(transport), extraction_model, key.expose()),
                meter: Arc::clone(&meter),
            }),
            #[cfg(target_os = "macos")]
            local: None,
            provider: "anthropic",
            model: prose_model.to_owned(),
            meter,
        },
        crate::engine::Engine::ClaudeCli { binary, .. } => {
            // No read shield: the adapter runs claude with no built-in tools
            // and no MCP servers, so the transcript has nothing to steer, and
            // its login needs the real $HOME (see TokioCliRunner's docs).
            let runner = Arc::new(crate::engine::TokioCliRunner::new(binary.clone(), deadline));
            EngineAdapters {
                prose: Box::new(fotw_summarize::claude_cli::ClaudeCliAdapter::new(
                    Arc::clone(&runner),
                    None,
                )),
                extraction: Box::new(fotw_summarize::claude_cli::ClaudeCliAdapter::new(
                    runner, None,
                )),
                #[cfg(target_os = "macos")]
                local: None,
                provider: "claude-cli",
                model: "claude-cli".to_owned(),
                meter,
            }
        }
        crate::engine::Engine::Codex { binary, .. } => {
            // Same shape as the claude arm, plus the read shield: codex is
            // agentic — it runs shell over the untrusted transcript — so the
            // child gets an empty $HOME (see TokioCliRunner's docs).
            let runner = Arc::new(crate::engine::TokioCliRunner::shielded(
                binary.clone(),
                deadline,
            ));
            EngineAdapters {
                prose: Box::new(fotw_summarize::codex_cli::CodexCliAdapter::new(
                    Arc::clone(&runner),
                    None,
                )),
                extraction: Box::new(fotw_summarize::codex_cli::CodexCliAdapter::new(
                    runner, None,
                )),
                #[cfg(target_os = "macos")]
                local: None,
                provider: "codex-cli",
                model: "codex-cli".to_owned(),
                meter,
            }
        }
    })
}

/// Ask an engine to name a meeting, over the daemon's real transport (#76).
///
/// The engine is an argument for [`summarize_meeting_on`]'s reason: enrichment
/// has one already, and re-resolving it here was one of the three keychain
/// reads a single meeting used to cost (#87).
///
/// # Errors
///
/// As [`title_meeting_with`].
pub async fn title_meeting_on(
    db: &mut Db,
    engine: &crate::engine::Engine,
    meeting_id: &str,
) -> Result<String, SummarizeRunError> {
    let transport = Arc::new(AllowlistedTransport::new());
    title_meeting_with(db, engine, meeting_id, transport).await
}

/// [`title_meeting_on`] over an injected transport.
///
/// Captures policy/input generations before loading the stored transcript.
/// It reads only a head into the title prompt, but does not trust an earlier
/// caller-owned copy that could precede a user edit. It never resolves the
/// engine again or reads a credential.
///
/// One [`LlmAdapter::complete`](fotw_summarize::adapter::LlmAdapter::complete)
/// against the cheap arm — naming a meeting is the lowest-difficulty task this
/// daemon has — and the answer goes through
/// [`clean_title`](fotw_summarize::title::clean_title) before it is anything
/// but bytes. A reply that is not a name is an error here, which is what puts
/// the meeting back on the local fallback.
///
/// # Errors
///
/// [`SummarizeRunError::NoTranscript`] with nothing to read, and whatever the
/// provider or the sanitizer refused.
pub async fn title_meeting_with<T>(
    db: &mut Db,
    engine: &crate::engine::Engine,
    meeting_id: &str,
    transport: Arc<T>,
) -> Result<String, SummarizeRunError>
where
    T: fotw_summarize::transport::HttpTransport + 'static,
{
    let stamp = PolicyStamp::capture(db, engine, meeting_id)?;
    let segments = stored_segments(db, meeting_id)?;
    if segments.is_empty() {
        return Err(SummarizeRunError::NoTranscript(meeting_id.to_owned()));
    }
    let redactions = crate::invitees::redactions(db, meeting_id);
    let model = Preset::Cheap
        .extraction_model()
        .unwrap_or("claude-haiku-4-5");
    let gate = RecordingGate::new(db.path().filter(|_| engine.is_local()));
    let turn = crate::local_run::Turn::wait(engine, meeting_id).await;
    if gate.recording() {
        return Err(SummarizeRunError::Deferred);
    }
    let built = engine_adapters(engine, &transport, model, model, TITLE_DEADLINE).await?;
    turn.step(0, 0);
    let borrowed = Mutex::new(db);
    let check = || {
        if gate.recording() {
            return Err(fotw_summarize::SummarizeError::Transport(
                SummarizeRunError::Deferred.to_string(),
            ));
        }
        let db = borrowed.lock().map_err(|_| changed())?;
        stamp.check(&db)
    };
    let adapter = GuardedAdapter::new(built.prose.as_ref(), &check);

    let document = TranscriptDocument::from_segments(&segments)
        .map_text(|text| fotw_web::documents::corrected_names(text, &redactions));
    let mut request = title::title_request(
        &document,
        title::head_indices(&document),
        adapter.model_id(),
    );
    request.max_output_tokens = request
        .max_output_tokens
        .min(adapter.capabilities().max_output_tokens);
    if engine.is_local() {
        while let Err(error) = adapter.check_context(&request).await {
            let source = request.document.as_mut().expect("title has a transcript");
            if !matches!(
                error,
                fotw_summarize::SummarizeError::ContextOverflow { .. }
            ) || source.indices.len() <= 1
            {
                built.finish().await;
                return Err(error.into());
            }
            source.indices.truncate(source.indices.len() / 2);
        }
    }
    let response = adapter.complete(&request).await;
    turn.releasing();
    built.finish().await;
    if gate.stopped() {
        return Err(SummarizeRunError::Deferred);
    }
    if let Ok(mut db) = borrowed.lock() {
        built.meter.record(&mut db, meeting_id);
    }
    check()?;
    let response = response?;
    // SUM-10, and it means something specific here: the cap is 64 output
    // tokens over an instruction that says "the title alone". A model that ran
    // into that did not answer the question, and the local fallback is more
    // honest than the first line of whatever it was writing instead.
    response.ensure_complete()?;

    title::clean_title(&response.text()).ok_or(SummarizeRunError::NotATitle)
}

/// Where a warning belongs relative to the summary it is about.
///
/// Not decoration. A caveat about the document *as a whole* that sits under two
/// thousand words of it is not a caveat anyone reads, and spec 8.6 calls the
/// grounding notice a **banner** for that reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    /// Above the prose. For something true of the whole summary.
    Leading,
    /// Below it. For something missing from one part of it.
    Trailing,
}

/// One pipeline warning, worded for a human and placed.
#[derive(Debug)]
struct UserWarning {
    /// The sentence the user reads.
    text: String,
    /// Where it goes in the rendered markdown.
    placement: Placement,
}

/// The pipeline warnings worth putting in front of a user, worded for one.
///
/// A deliberately chosen subset rather than every [`Warning`], and the match is
/// **exhaustive on purpose**: a [`Warning`] is a fact about a pipeline run, and
/// only some facts about a run are things to say to the person reading the
/// summary. Adding a variant should force that decision here rather than
/// defaulting it either way.
///
/// This is the daemon's only channel for saying something about a run, and it
/// reaches all three surfaces: the admonition in `body_md` (web pane, exports,
/// MCP, search), a `warning :` line in `fotwd summarize`, and an
/// `EnrichReport` problem in `fotwd record`. That is why the copy is written
/// for a human here rather than at any one of them.
fn user_warnings(outcome: &SummaryOutcome) -> Vec<UserWarning> {
    // Under map-reduce the chunks that answered well keep their items, so the
    // honest wording depends on whether anything survived (#75).
    let salvaged = outcome.validation.extraction.item_count() > 0;
    outcome
        .warnings
        .iter()
        .filter_map(|warning| match warning {
            // Spec 8.6's own banner, plus the number behind it. The threshold
            // is a verdict; the measured percentage is what lets someone weigh
            // it against how much they already trust the meeting. The string
            // comes from the coverage module so it cannot drift into
            // "accuracy" three layers up, which that module's docs forbid.
            Warning::LowGrounding { coverage } => Some(UserWarning {
                text: format!(
                    "{LOW_GROUNDING_BANNER} {:.0}% of its substantive claims cite the \
                     transcript, against a {:.0}% threshold.",
                    coverage * 100.0,
                    LOW_GROUNDING_THRESHOLD * 100.0
                ),
                placement: Placement::Leading,
            }),
            Warning::ExtractionFailed { detail } => Some(UserWarning {
                text: format!(
                    "Extraction failed ({detail}) — {}. The notes above came from a separate \
                     call and are unaffected.",
                    if salvaged {
                        "some structured items may be missing"
                    } else {
                        "no action items were extracted from this meeting"
                    }
                ),
                placement: Placement::Trailing,
            }),
            // **Provenance, not a warning** (#84). Under `Preset::Local`
            // map-reduce is the *normal* path — a 32K context puts spec 8.1's
            // single-shot budget below an hour of meeting — so an alarm here
            // would fire on every run of a configuration this crate supports,
            // which is exactly the failure the cache miss it shipped alongside
            // was. It is also nothing the user can act on: they cannot make
            // the meeting shorter after the fact. The generation path is stored
            // with the summary alongside the prompt hash.
            Warning::MapReduced { .. } => None,
            // Otherwise a reader takes the repeated headings for a fault.
            Warning::PartsNotMerged { parts } => Some(UserWarning {
                text: format!(
                    "This summary is in {parts} parts, in the order of the meeting, because \
                     they were too long to merge. The same point can appear in more than one."
                ),
                placement: Placement::Leading,
            }),
            // A cost diagnostic. It says Call B paid full input price for a
            // prefix Call A had already cached — money, not meaning, and
            // nothing the reader of a summary can do about it. #84 made it
            // truthful (it used to fire on every CLI run, because
            // `expects_cache_hit` never looked at `prompt_cache`); truthful
            // still does not make it user copy.
            Warning::CachePrefixMissed => None,
            // Already surfaced, and better: `fotwd summarize` prints a
            // `dropped :` line of its own from `validation.dropped`, and spec
            // 8.6's wording for it lives on `ValidationReport::drop_notice`.
            // Rendering it here too would say it twice in one screen.
            Warning::ItemsDropped { .. } => None,
        })
        .collect()
}

/// Rebuild `TranscriptSegment`s from stored rows.
///
/// The store keeps only what a transcript *is*; the provider-specific fields
/// the summariser wants (`session_id`, `revision`, `timestamp_source`) are
/// reconstructed rather than persisted, because they describe how the text was
/// obtained rather than what it says.
///
/// Scoped to `meeting_id` as well as the transcript (#336): nothing in the
/// schema yet ties a segment's own meeting to its transcript's, and every
/// summary, title and shared document is built from what this returns, so a
/// row naming another meeting must never be read as this one's words.
pub(crate) fn load_segments(
    db: &Db,
    meeting_id: &str,
    transcript_id: &str,
) -> Result<Vec<TranscriptSegment>, fotw_store::StoreError> {
    let mut stmt = db.conn().prepare(
        "SELECT s.id, s.start_ms, s.end_ms, s.channel, s.speaker_label, s.text, s.confidence,
                s.is_final, s.words
           FROM segments s JOIN transcripts t ON t.id = s.transcript_id
          WHERE s.transcript_id = ?1 AND s.meeting_id = ?2 AND t.meeting_id = ?2
          ORDER BY s.idx",
    )?;
    let rows = stmt.query_map([transcript_id, meeting_id], |r| {
        let channel: String = r.get(3)?;
        let words: Option<Vec<u8>> = r.get(8)?;
        Ok(TranscriptSegment {
            id: r.get(0)?,
            session_id: transcript_id.to_owned(),
            source: if channel == "mic" {
                Source::Mic
            } else {
                Source::System
            },
            speaker: r.get(4)?,
            text: r.get(5)?,
            start_ms: r.get::<_, i64>(1)? as u64,
            end_ms: r.get::<_, i64>(2)? as u64,
            words: words
                .as_deref()
                .and_then(crate::persist::decode_words)
                .unwrap_or_default(),
            confidence: r.get(6)?,
            language: None,
            is_final: r.get::<_, i64>(7)? != 0,
            revision: 0,
            provider: "stored".to_owned(),
            model: "stored".to_owned(),
            timestamp_source: TimestampSource::Provider,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fotw_summarize::coverage::CoverageReport;
    use fotw_summarize::validate::ValidationReport;

    /// A recording that starts during a run ends that run, even if the
    /// recording is over by the next look.
    #[test]
    fn a_recording_started_mid_run_closes_the_gate_for_good() {
        let root = tempfile::tempdir().unwrap();
        let gate = RecordingGate::new(Some(&root.path().join("db.sqlite3")));
        assert!(!gate.recording());
        let mut wal = fotw_pipeline::wal::SessionWal::create(
            crate::retention::sessions_dir(root.path()),
            16_000,
            1,
        )
        .unwrap();
        wal.write_system(&[0.25; 160]).unwrap();
        wal.flush().unwrap();
        let started = std::time::Instant::now();
        while !gate.recording() {
            assert!(started.elapsed() < std::time::Duration::from_secs(3));
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        wal.finalize().unwrap();
        assert!(gate.recording() && gate.stopped());
        assert!(!RecordingGate::new(None).recording());
    }

    /// A `SummaryOutcome` carrying exactly `warnings` and nothing else of note.
    ///
    /// Built by hand rather than by running the pipeline: what is under test is
    /// the wording and the placement *this* crate chooses, and reaching a
    /// map-reduce warning through a real run would mean a 20k-token fixture for
    /// a decision that is three lines of match arm.
    fn outcome_with(warnings: Vec<Warning>) -> SummaryOutcome {
        SummaryOutcome {
            blocks: Vec::new(),
            coverage: CoverageReport {
                claims: Vec::new(),
                cited_claims: 0,
                total_claims: 0,
            },
            validation: ValidationReport {
                extraction: fotw_summarize::Extraction::default(),
                dropped: Vec::new(),
                adjusted: Vec::new(),
            },
            warnings,
            prompt_hash: String::new(),
            prompt_version: "test",
            usage_a: fotw_summarize::Usage::default(),
            usage_b: fotw_summarize::Usage::default(),
            map_reduced: false,
        }
    }

    #[test]
    fn a_weakly_grounded_summary_is_worded_for_the_user() {
        let warnings = user_warnings(&outcome_with(vec![Warning::LowGrounding { coverage: 0.4 }]));
        let [warning] = warnings.as_slice() else {
            panic!("spec 8.6's threshold was measured and then dropped: {warnings:?}");
        };
        // Spec 8.6 owns the wording, and owns it in one place -- the metric is
        // "transcript grounding" and never "accuracy" (see the coverage module).
        assert!(
            warning.text.contains("low transcript grounding"),
            "{warning:?}"
        );
        assert!(
            !warning.text.to_lowercase().contains("accuracy"),
            "{warning:?}"
        );
        // The number, not just the verdict: "low" is a threshold, 40% is a
        // fact the user can weigh against how much they trust the meeting.
        assert!(warning.text.contains("40%"), "{warning:?}");
        // A banner is above the thing it is about.
        assert_eq!(warning.placement, Placement::Leading);
    }

    #[test]
    fn map_reduce_is_provenance_and_never_alarms_the_user() {
        // #84: under `Preset::Local` map-reduce is the *normal* path -- a 32K
        // context puts spec 8.1's single-shot budget below an hour of meeting
        // -- so an alarm here would fire on every run of a supported
        // configuration, which is the same failure as the cache miss it
        // shipped alongside. The fact is already carried as provenance on
        // `SummaryOutcome::map_reduced`.
        let warnings = user_warnings(&outcome_with(vec![Warning::MapReduced { chunks: 4 }]));
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn a_summary_left_in_parts_says_so_above_the_text() {
        let warnings = user_warnings(&outcome_with(vec![Warning::PartsNotMerged { parts: 3 }]));
        let [warning] = warnings.as_slice() else {
            panic!("{warnings:?}");
        };
        assert!(warning.text.contains("3 parts"), "{warning:?}");
        assert_eq!(warning.placement, Placement::Leading);
    }

    #[test]
    fn a_cache_miss_is_a_cost_diagnostic_and_never_reaches_the_user() {
        // Truthful since #84, and still not user copy: it says Call B paid
        // full input price for a prefix Call A had cached, which belongs in a
        // cost report rather than next to a summary.
        let warnings = user_warnings(&outcome_with(vec![Warning::CachePrefixMissed]));
        assert!(warnings.is_empty(), "{warnings:?}");
    }
}
