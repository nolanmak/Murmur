//! The real [`Preparer`]: the configured summary engine running the release
//! cut, summary, render and review (#326 integration of #329 and #330).
//!
//! The engine is resolved on every call rather than once at start-up, so a
//! user who configures or changes the engine after the daemon started gets
//! release without a restart, and the engine id recorded with each decision
//! (D11, D19) is the one that actually prepared the row.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use fotw_secrets::KeyStore;
use fotw_summarize::Preset;

use crate::engine::Engine;
use crate::release::types::{
    BoxFuture, Cut, Finding, Payload, PrepareError, PrepareInput, Preparer, ReleaseSummary,
};
use crate::summarize::EngineAdapters;
use crate::summary_guard::{GuardedAdapter, PolicyStamp};

/// Resolves the configured engine per call; see the module docs.
pub struct EnginePreparer {
    store: &'static dyn KeyStore,
    root: PathBuf,
}

impl EnginePreparer {
    /// A preparer over the library at `root` and the daemon's key store.
    #[must_use]
    pub fn new(store: &'static dyn KeyStore, root: PathBuf) -> Self {
        Self { store, root }
    }

    async fn adapters(
        &self,
        input: &PrepareInput,
    ) -> Result<
        (
            // First, so that it is dropped last: after the model's process.
            crate::local_run::Turn,
            EngineAdapters,
            Mutex<fotw_store::Db>,
            PolicyStamp,
        ),
        PrepareError,
    > {
        let db = crate::open_library(&self.root).map_err(|_| PrepareError::ModelFailed)?;
        let engine =
            crate::engine::resolve_engine(self.store, &db).ok_or(PrepareError::PolicyRefused)?;
        crate::invitees::check_egress(&db, input.include_summary_spellings)?;
        let stamp = PolicyStamp::capture_typed(&db, &engine, &input.meeting_id)?;
        let model = Preset::Balanced
            .prose_model()
            .ok_or(PrepareError::ModelFailed)?;
        let transport = Arc::new(crate::transport::AllowlistedTransport::new());
        let turn = crate::local_run::Turn::wait(&engine, &input.meeting_id).await;
        let adapters = crate::summarize::engine_adapters(
            &engine,
            &transport,
            model,
            model,
            crate::release::cut::DEADLINE,
        )
        .await
        .map_err(|_| PrepareError::ModelFailed)?;
        turn.step(0, 0);
        Ok((turn, adapters, Mutex::new(db), stamp))
    }

    /// The engine configured right now. Policy refusal is the worker's
    /// pre-pass check (D18); here "no engine" means the call cannot run.
    fn engine(&self) -> Result<Engine, PrepareError> {
        let db = crate::open_library(&self.root).map_err(|_| PrepareError::ModelFailed)?;
        crate::engine::resolve_engine(self.store, &db).ok_or(PrepareError::PolicyRefused)
    }
}

/// Engine kind plus model name (D11): the unit the auto unlock counts in.
///
/// Only the API engine is told a model. The CLI engines run whatever model
/// the CLI defaults to, which this process cannot see, so their id says
/// `default` rather than naming a model that may not have run.
fn engine_id_for(engine: &Engine) -> String {
    match engine {
        #[cfg(target_os = "macos")]
        Engine::Local(local) => format!("local:{}", local.config().model_id),
        Engine::Anthropic { .. } => format!(
            "anthropic-api:{}",
            Preset::Balanced.prose_model().unwrap_or("default")
        ),
        Engine::ClaudeCli { .. } => "claude-cli:default".to_owned(),
        Engine::Codex { .. } => "codex-cli:default".to_owned(),
    }
}

impl Preparer for EnginePreparer {
    fn cut<'a>(&'a self, input: &'a PrepareInput) -> BoxFuture<'a, Result<Cut, PrepareError>> {
        Box::pin(async move {
            let (_turn, adapters, db, stamp) = self.adapters(input).await?;
            let spent = crate::spend::RecordOnDrop {
                meter: std::sync::Arc::clone(&adapters.meter),
                db: &db,
                meeting_id: &input.meeting_id,
            };
            let check = || {
                let db = db.lock().map_err(|_| crate::summary_guard::changed())?;
                crate::invitees::check_egress(&db, input.include_summary_spellings)
                    .map_err(|_| crate::summary_guard::changed())?;
                stamp.check(&db)
            };
            let guarded = GuardedAdapter::new(adapters.prose.as_ref(), &check);
            let result = crate::release::cut::run_with(&guarded, &adapters.model, input).await;
            adapters.finish().await;
            drop(spent);
            let db = db.into_inner().map_err(|_| PrepareError::ModelFailed)?;
            crate::invitees::check_egress(&db, input.include_summary_spellings)?;
            stamp.check_typed(&db)?;
            result
        })
    }

    fn summarize<'a>(
        &'a self,
        input: &'a PrepareInput,
        retained: &'a [usize],
    ) -> BoxFuture<'a, Result<ReleaseSummary, PrepareError>> {
        Box::pin(async move {
            let (_turn, adapters, db, stamp) = self.adapters(input).await?;
            let spent = crate::spend::RecordOnDrop {
                meter: std::sync::Arc::clone(&adapters.meter),
                db: &db,
                meeting_id: &input.meeting_id,
            };
            let check = || {
                let db = db.lock().map_err(|_| crate::summary_guard::changed())?;
                crate::invitees::check_egress(&db, input.include_summary_spellings)
                    .map_err(|_| crate::summary_guard::changed())?;
                stamp.check(&db)
            };
            let guarded = GuardedAdapter::new(adapters.prose.as_ref(), &check);
            let result =
                crate::release::summary::run_with(&guarded, &adapters.model, input, retained).await;
            adapters.finish().await;
            drop(spent);
            let db = db.into_inner().map_err(|_| PrepareError::ModelFailed)?;
            crate::invitees::check_egress(&db, input.include_summary_spellings)?;
            stamp.check_typed(&db)?;
            result
        })
    }

    fn render(
        &self,
        input: &PrepareInput,
        retained: &[usize],
        summary: &ReleaseSummary,
    ) -> Result<Payload, PrepareError> {
        crate::release::render::render(input, retained, summary)
    }

    fn review<'a>(
        &'a self,
        input: &'a PrepareInput,
        retained: &'a [usize],
        payload: &'a Payload,
    ) -> BoxFuture<'a, Result<Vec<Finding>, PrepareError>> {
        Box::pin(async move {
            let (_turn, adapters, db, stamp) = self.adapters(input).await?;
            let spent = crate::spend::RecordOnDrop {
                meter: std::sync::Arc::clone(&adapters.meter),
                db: &db,
                meeting_id: &input.meeting_id,
            };
            let check = || {
                let db = db.lock().map_err(|_| crate::summary_guard::changed())?;
                crate::invitees::check_egress(&db, input.include_summary_spellings)
                    .map_err(|_| crate::summary_guard::changed())?;
                stamp.check(&db)
            };
            let guarded = GuardedAdapter::new(adapters.prose.as_ref(), &check);
            let result = crate::release::review::run_with(
                &guarded,
                &adapters.model,
                input,
                retained,
                payload,
            )
            .await;
            adapters.finish().await;
            drop(spent);
            let db = db.into_inner().map_err(|_| PrepareError::ModelFailed)?;
            crate::invitees::check_egress(&db, input.include_summary_spellings)?;
            stamp.check_typed(&db)?;
            result
        })
    }

    fn engine_id(&self) -> String {
        self.engine()
            .map_or_else(|_| "none".to_owned(), |engine| engine_id_for(&engine))
    }
}
