//! What model calls cost on the user's own key: metered as they are answered,
//! and estimated before they are sent (#34).
//!
//! Only the Anthropic API is billed by the token. A CLI run is part of the
//! user's subscription and a local one is free; a list price beside either
//! would report money nobody spent.
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use fotw_store::Db;
use fotw_summarize::adapter::{AnnotatedBlock, Usage};
use fotw_summarize::capabilities::CacheTtl;
use fotw_summarize::pricing::run_cost_micros;
use fotw_summarize::transport::BoxFuture;
use fotw_summarize::{Capabilities, LlmAdapter, LlmRequest, LlmResponse, SummarizeError};
use fotw_web::documents::CostEstimate;

/// What the calls through one engine have cost so far, at list price.
#[derive(Debug, Default)]
pub(crate) struct Meter {
    micros: AtomicI64,
    answered: AtomicBool,
    unpriced: AtomicBool,
}

impl Meter {
    /// The total, or `None` when nothing was answered or a call ran on a model
    /// without a known price: part of a total would read as all of it.
    pub(crate) fn micros(&self) -> Option<i64> {
        (self.answered.load(Ordering::Acquire) && !self.unpriced.load(Ordering::Acquire))
            .then(|| self.micros.load(Ordering::Acquire))
    }

    /// Record the total against a meeting that has no summary row to carry it.
    /// Best effort: a total that cannot be saved must not cost the result.
    pub(crate) fn record(&self, db: &mut Db, meeting_id: &str) {
        if let Some(micros) = self.micros().filter(|micros| *micros > 0) {
            let _ = db.record_model_spend(meeting_id, micros);
        }
    }
}

/// Records a [`Meter`] when dropped, so a call answered before its caller was
/// cancelled still counts.
pub(crate) struct RecordOnDrop<'a> {
    pub(crate) meter: std::sync::Arc<Meter>,
    pub(crate) db: &'a Mutex<Db>,
    pub(crate) meeting_id: &'a str,
}

impl Drop for RecordOnDrop<'_> {
    fn drop(&mut self) {
        if let Ok(mut db) = self.db.lock() {
            self.meter.record(&mut db, self.meeting_id);
        }
    }
}

fn today() -> String {
    let (y, m, d) = crate::okf::ymd_utc(fotw_store::now_ms());
    format!("{y:04}-{m:02}-{d:02}")
}

fn cache_ttl(request: &LlmRequest) -> CacheTtl {
    request
        .document
        .as_ref()
        .map_or(CacheTtl::None, |document| document.cache_ttl)
}

/// Adds every answer to a [`Meter`]. A call dropped before its answer arrives
/// may still be billed, and the provider never says for how much.
pub(crate) struct Metered<A> {
    pub(crate) inner: A,
    pub(crate) meter: std::sync::Arc<Meter>,
}

impl<A: LlmAdapter> LlmAdapter for Metered<A> {
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }
    fn model_id(&self) -> &str {
        self.inner.model_id()
    }
    fn count_tokens<'a>(
        &'a self,
        request: &'a LlmRequest,
    ) -> BoxFuture<'a, Result<Option<usize>, SummarizeError>> {
        self.inner.count_tokens(request)
    }
    fn complete<'a>(
        &'a self,
        request: &'a LlmRequest,
    ) -> BoxFuture<'a, Result<LlmResponse, SummarizeError>> {
        Box::pin(async move {
            let response = self.inner.complete(request).await?;
            let call = [(request.model.as_str(), &response.usage)];
            match run_cost_micros(&call, cache_ttl(request), &today()) {
                Some(micros) => {
                    self.meter.micros.fetch_add(micros, Ordering::AcqRel);
                }
                None => self.meter.unpriced.store(true, Ordering::Release),
            }
            self.meter.answered.store(true, Ordering::Release);
            Ok(response)
        })
    }
}

struct Counted {
    model: String,
    input: usize,
    ttl: CacheTtl,
    max_output: usize,
    structured: bool,
}

/// Asks the provider to count each request instead of answering it, so the code
/// that makes a run also prices it, on the same bytes.
pub(crate) struct Counting<'a> {
    inner: &'a dyn LlmAdapter,
    calls: &'a Mutex<Vec<Counted>>,
}

/// The requests counted so far.
#[derive(Default)]
pub(crate) struct Count(Mutex<Vec<Counted>>);

impl Count {
    pub(crate) fn through<'a>(&'a self, inner: &'a dyn LlmAdapter) -> Counting<'a> {
        Counting {
            inner,
            calls: &self.0,
        }
    }

    /// Price the counted calls. `typical_output` is for a prose call and a
    /// structured one. `None` when a model has no known price.
    ///
    /// All input is priced as written to the cache where the request asks for
    /// that. The few lines after the cached part cost a fifth less, so this is
    /// high by well under a percent on a real transcript.
    ///
    /// `repairs` is whether a refused answer is sent back once, with the same
    /// input; the highest price then covers both calls.
    pub(crate) fn estimate(
        self,
        typical_output: (usize, usize),
        repairs: bool,
    ) -> Option<CostEstimate> {
        let calls = self
            .0
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let date = today();
        let total = |output: &dyn Fn(&Counted) -> usize| {
            calls.iter().try_fold(0_i64, |sum, call| {
                let (input_tokens, cache_creation_input_tokens) = match call.ttl {
                    CacheTtl::None => (call.input, 0),
                    _ => (0, call.input),
                };
                let usage = Usage {
                    input_tokens,
                    output_tokens: output(call),
                    cache_creation_input_tokens,
                    cache_read_input_tokens: 0,
                };
                Some(sum + run_cost_micros(&[(&call.model, &usage)], call.ttl, &date)?)
            })
        };
        let cost_micros = total(&|call| {
            let (prose, structured) = typical_output;
            call.max_output
                .min(if call.structured { structured } else { prose })
        })?;
        let max_cost_micros = || {
            let once = total(&|call| call.max_output)?;
            if !repairs {
                return Some(once);
            }
            calls.iter().try_fold(2 * once, |sum, call| {
                let refused = Usage {
                    input_tokens: call.max_output,
                    ..Usage::default()
                };
                Some(sum + run_cost_micros(&[(&call.model, &refused)], CacheTtl::None, &date)?)
            })
        };
        Some(CostEstimate {
            input_tokens: calls.iter().map(|call| call.input).sum(),
            cost_micros,
            max_cost_micros: max_cost_micros(),
        })
    }
}

impl LlmAdapter for Counting<'_> {
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }
    fn model_id(&self) -> &str {
        self.inner.model_id()
    }
    fn complete<'a>(
        &'a self,
        request: &'a LlmRequest,
    ) -> BoxFuture<'a, Result<LlmResponse, SummarizeError>> {
        Box::pin(async move {
            let input = self.inner.count_tokens(request).await?.ok_or(
                SummarizeError::UnsupportedCapability {
                    capability: "count_tokens",
                },
            )?;
            let structured = request.output_format.is_some();
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(Counted {
                    model: request.model.clone(),
                    input,
                    ttl: cache_ttl(request),
                    max_output: request.max_output_tokens,
                    structured,
                });
            }
            // Enough of an answer for the caller to go on to its next request.
            let text = if structured {
                r#"{"action_items":[],"decisions":[],"open_questions":[],"follow_ups":[],"topics":[]}"#
            } else {
                "Counted."
            };
            Ok(LlmResponse {
                blocks: vec![AnnotatedBlock {
                    text: text.to_owned(),
                    citations: Vec::new(),
                }],
                stop_reason: None,
                usage: Usage::default(),
            })
        })
    }
}
