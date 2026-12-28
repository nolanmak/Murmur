//! Resuming a local summary that was cut short.
//!
//! Summarizing a long meeting on this Mac takes many model calls, and a quit,
//! a crash or the job deadline used to throw all of them away. This wraps the
//! adapter: an answer is saved before it is used, and a later run that would
//! send the same request gets the saved answer instead of a second inference.
//!
//! There is no separate plan to keep in step. Chunking and merging are
//! deterministic, so a resumed run asks for the same things in the same order,
//! and the key is a hash of the whole request plus the exact model. Anything
//! that would change the answer changes the request: the transcript lines, the
//! notes, the template, the language instruction, the output limits.
use std::sync::Mutex;

use fotw_store::Db;
use fotw_summarize::adapter::{AnnotatedBlock, Usage};
use fotw_summarize::transport::BoxFuture;
use fotw_summarize::{Capabilities, LlmAdapter, LlmRequest, LlmResponse, SummarizeError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Keys of extraction answers start with this, so they can be dropped alone.
pub(crate) const EXTRACTION: &str = "x:";

#[derive(Serialize, Deserialize)]
struct Saved {
    blocks: Vec<AnnotatedBlock>,
    stop_reason: Option<String>,
    usage: Usage,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) struct Checkpointed<'a, 'db> {
    inner: &'a dyn LlmAdapter,
    db: &'a Mutex<&'db mut Db>,
    meeting: &'a str,
    /// The last answer handed to the pipeline, saved or new.
    last: Mutex<Option<String>>,
    kept_any: std::sync::atomic::AtomicBool,
}

impl<'a, 'db> Checkpointed<'a, 'db> {
    pub(crate) fn new(
        inner: &'a dyn LlmAdapter,
        db: &'a Mutex<&'db mut Db>,
        meeting: &'a str,
    ) -> Self {
        Self {
            inner,
            db,
            meeting,
            last: Mutex::new(None),
            kept_any: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Whether this run saved an answer that was not there before.
    pub(crate) fn kept_any(&self) -> bool {
        self.kept_any.load(std::sync::atomic::Ordering::Acquire)
    }

    fn key(&self, request: &LlmRequest) -> String {
        let mut hash = Sha256::new();
        hash.update(self.inner.model_id());
        hash.update([0]);
        // A request carries the whole transcript but asks about some of it.
        // Only the lines it sends count, with the numbers they are cited by.
        let mut rest = request.clone();
        if let Some(part) = rest.document.take() {
            hash.update(part.title);
            for block in part.document.blocks_for(&part.indices) {
                hash.update([0]);
                hash.update(block.to_string());
            }
        }
        // The Debug form covers every other field, including any added later.
        // If that form changes, the worst case is one repeated call.
        hash.update([0]);
        hash.update(format!("{rest:?}"));
        let kind = if request.output_format.is_some() {
            EXTRACTION
        } else {
            "p:"
        };
        format!("{kind}{}", hex(&hash.finalize()))
    }

    fn saved(&self, key: &str) -> Option<LlmResponse> {
        let db = self.db.lock().ok()?;
        let json = db.summary_checkpoint(self.meeting, key).ok()??;
        let saved: Saved = serde_json::from_str(&json).ok()?;
        Some(LlmResponse {
            blocks: saved.blocks,
            stop_reason: saved.stop_reason,
            usage: saved.usage,
        })
    }

    /// A checkpoint that cannot be written only costs a repeated call later.
    fn save(&self, key: &str, response: &LlmResponse) {
        if response.ensure_complete().is_err() || response.text().trim().is_empty() {
            return;
        }
        let saved = Saved {
            blocks: response.blocks.clone(),
            stop_reason: response.stop_reason.clone(),
            usage: response.usage,
        };
        if let Ok(json) = serde_json::to_string(&saved)
            && let Ok(mut db) = self.db.lock()
            && db.put_summary_checkpoint(self.meeting, key, &json).is_ok()
        {
            self.kept_any
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }

    /// The run failed. If the pipeline refused an answer, forget it, or every
    /// retry would be given the same one. An interruption keeps them all.
    pub(crate) fn failed(&self, error: &SummarizeError) {
        let refused = matches!(
            error,
            SummarizeError::EmptyResponse
                | SummarizeError::SchemaViolation(_)
                | SummarizeError::Decode(_)
        );
        if refused
            && let Some(key) = self.last.lock().ok().and_then(|mut last| last.take())
            && let Ok(mut db) = self.db.lock()
        {
            let _ = db.clear_summary_checkpoints(self.meeting, &key);
        }
    }
}

impl LlmAdapter for Checkpointed<'_, '_> {
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }
    fn model_id(&self) -> &str {
        self.inner.model_id()
    }
    fn check_context<'a>(
        &'a self,
        request: &'a LlmRequest,
    ) -> BoxFuture<'a, Result<(), SummarizeError>> {
        self.inner.check_context(request)
    }
    fn complete<'a>(
        &'a self,
        request: &'a LlmRequest,
    ) -> BoxFuture<'a, Result<LlmResponse, SummarizeError>> {
        Box::pin(async move {
            let key = self.key(request);
            let response = match self.saved(&key) {
                Some(response) => response,
                None => {
                    let response = self.inner.complete(request).await?;
                    self.save(&key, &response);
                    response
                }
            };
            if let Ok(mut last) = self.last.lock() {
                *last = Some(key);
            }
            Ok(response)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fotw_store::NewMeeting;
    use fotw_summarize::document::TranscriptDocument;
    use fotw_summarize::pipeline::{Pipeline, PipelineConfig};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const NO_ITEMS: &str =
        r#"{"action_items":[],"decisions":[],"open_questions":[],"follow_ups":[],"topics":[]}"#;

    /// A small-context local model that answers from its input, and can stop
    /// answering after a number of calls.
    struct Model {
        id: &'static str,
        calls: AtomicUsize,
        stop_after: usize,
        reply: Option<&'static str>,
    }
    impl Model {
        fn new(stop_after: usize) -> Self {
            Self {
                id: "fixture@sha256:1",
                calls: AtomicUsize::new(0),
                stop_after,
                reply: None,
            }
        }
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }
    impl LlmAdapter for Model {
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                strict_json_schema: true,
                usable_context_tokens: 2_000,
                max_output_tokens: 128,
                ..Capabilities::local_default()
            }
        }
        fn model_id(&self) -> &str {
            self.id
        }
        fn complete<'a>(
            &'a self,
            request: &'a LlmRequest,
        ) -> BoxFuture<'a, Result<LlmResponse, SummarizeError>> {
            Box::pin(async move {
                let call = self.calls.fetch_add(1, Ordering::SeqCst);
                if call >= self.stop_after {
                    return Err(SummarizeError::Transport("the app quit".into()));
                }
                let digest = hex(&Sha256::digest(format!("{request:?}")));
                let text = match self.reply {
                    Some(reply) => reply.into(),
                    None if request.output_format.is_some() => NO_ITEMS.into(),
                    None => format!("Part {}", &digest[..8]),
                };
                Ok(LlmResponse {
                    blocks: vec![AnnotatedBlock {
                        text,
                        citations: vec![],
                    }],
                    stop_reason: Some("end_turn".into()),
                    usage: Usage::default(),
                })
            })
        }
    }

    fn library() -> (Db, String) {
        let mut db = Db::open_in_memory(&fotw_store::DbKey::from_bytes([7; 32])).unwrap();
        let id = db.meetings().create(NewMeeting::new("dev", "UTC")).unwrap();
        (db, id)
    }

    fn meeting(edit: Option<usize>) -> TranscriptDocument {
        let segments: Vec<_> = (0..200)
            .map(|n| {
                let mut s = fotw_stt::TranscriptSegment::new(
                    "session",
                    fotw_stt::Source::System,
                    "fixture",
                    "fixture",
                );
                s.id = format!("{n:04}");
                s.speaker = Some(format!("S{}", n % 2));
                s.text = if edit == Some(n) {
                    "this one line was corrected afterwards by hand".into()
                } else {
                    format!("statement number {n} about the plan for the coming quarter")
                };
                s.start_ms = n as u64 * 1_000;
                s.end_ms = s.start_ms + 900;
                s.is_final = true;
                s
            })
            .collect();
        TranscriptDocument::from_segments(&segments)
    }

    /// One run over a long meeting; the markdown, or why it stopped.
    fn run(
        db: &mut Db,
        id: &str,
        model: &Model,
        document: &TranscriptDocument,
    ) -> Result<String, SummarizeError> {
        run_reporting(db, id, model, document, &|_, _| {})
    }

    fn run_reporting(
        db: &mut Db,
        id: &str,
        model: &Model,
        document: &TranscriptDocument,
        progress: &fotw_summarize::pipeline::ProgressFn<'_>,
    ) -> Result<String, SummarizeError> {
        let db = Mutex::new(db);
        let kept = Checkpointed::new(model, &db, id);
        let pipeline = Pipeline::new(&kept, &kept).with_config(PipelineConfig {
            max_output_tokens: 128,
            ..PipelineConfig::default()
        });
        let pipeline = pipeline.with_progress(progress);
        let outcome = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(pipeline.run(document, ""));
        if let Err(error) = &outcome {
            kept.failed(error);
        }
        outcome.map(|outcome| outcome.markdown())
    }

    #[test]
    fn a_run_cut_short_resumes_where_it_stopped_with_the_same_result() {
        let document = meeting(None);
        let (mut db, id) = library();
        let whole = Model::new(usize::MAX);
        let expected = run(&mut db, &id, &whole, &document).unwrap();
        assert!(whole.calls() > 8, "a long meeting takes many calls");

        let (mut db, id) = library();
        let first = Model::new(5);
        assert!(run(&mut db, &id, &first, &document).is_err());
        let second = Model::new(usize::MAX);
        assert_eq!(run(&mut db, &id, &second, &document).unwrap(), expected);
        assert_eq!(
            second.calls(),
            whole.calls() - 5,
            "only what was missing is asked for"
        );
    }

    #[test]
    fn progress_counts_every_call_and_a_resumed_run_does_not_start_from_nothing() {
        let steps = |model: &Model, db: &mut Db, id: &str| {
            let seen = Mutex::new(Vec::new());
            let _ = run_reporting(db, id, model, &meeting(None), &|done, total| {
                seen.lock().unwrap().push((done, total, model.calls()));
            });
            seen.into_inner().unwrap()
        };
        let (mut db, id) = library();
        let whole = Model::new(usize::MAX);
        let seen = steps(&whole, &mut db, &id);
        let total = whole.calls();
        // The total is right from the start and is what the run then does.
        let expected: Vec<_> = (0..=total).map(|n| (n, total, n)).collect();
        assert_eq!(seen, expected);

        let (mut db, id) = library();
        assert_eq!(
            steps(&Model::new(5), &mut db, &id).last(),
            Some(&(5, total, 5))
        );
        let rest = Model::new(usize::MAX);
        let seen = steps(&rest, &mut db, &id);
        // The five saved answers count without asking the model again.
        assert_eq!(seen[5], (5, total, 0));
        assert_eq!(seen.last(), Some(&(total, total, total - 5)));

        // A short meeting is one call for the text and one for the items.
        let short = Model {
            reply: None,
            ..Model::new(usize::MAX)
        };
        let segments: Vec<_> = meeting(None)
            .segments()
            .iter()
            .take(3)
            .map(|s| {
                let mut segment = fotw_stt::TranscriptSegment::new(
                    "session",
                    fotw_stt::Source::System,
                    "fixture",
                    "fixture",
                );
                segment.text.clone_from(&s.text);
                segment.start_ms = s.start_ms;
                segment.end_ms = s.end_ms;
                segment.is_final = true;
                segment
            })
            .collect();
        let last = Mutex::new((0, 0));
        run_reporting(
            &mut db,
            &id,
            &short,
            &TranscriptDocument::from_segments(&segments),
            &|done, total| *last.lock().unwrap() = (done, total),
        )
        .unwrap();
        assert_eq!(*last.lock().unwrap(), (2, 2));
    }

    /// An edit can move every chunk boundary after it, so it is the parts
    /// before it that are kept.
    #[test]
    fn an_edit_late_in_a_meeting_keeps_the_parts_before_it() {
        let (mut db, id) = library();
        let model = Model::new(usize::MAX);
        run(&mut db, &id, &model, &meeting(None)).unwrap();
        let again = Model::new(usize::MAX);
        run(&mut db, &id, &again, &meeting(Some(190))).unwrap();
        assert!(again.calls() > 0, "the edited part is asked for again");
        assert!(again.calls() < model.calls(), "earlier parts are kept");
    }

    #[test]
    fn another_model_or_meeting_never_gets_the_saved_answers() {
        let document = meeting(None);
        let (mut db, id) = library();
        let model = Model::new(usize::MAX);
        run(&mut db, &id, &model, &document).unwrap();
        let updated = Model {
            id: "fixture@sha256:2",
            ..Model::new(usize::MAX)
        };
        run(&mut db, &id, &updated, &document).unwrap();
        assert_eq!(updated.calls(), model.calls());
        let other = db.meetings().create(NewMeeting::new("dev", "UTC")).unwrap();
        let elsewhere = Model::new(usize::MAX);
        run(&mut db, &other, &elsewhere, &document).unwrap();
        assert_eq!(elsewhere.calls(), model.calls());
    }

    #[test]
    fn an_answer_the_pipeline_refused_is_asked_for_again() {
        let (mut db, id) = library();
        // Not blank, but nothing is left once the markers are taken out.
        let bad = Model {
            reply: Some("[[seg:0]]"),
            ..Model::new(usize::MAX)
        };
        assert!(run(&mut db, &id, &bad, &meeting(None)).is_err());
        let good = Model::new(usize::MAX);
        run(&mut db, &id, &good, &meeting(None)).unwrap();
    }

    #[test]
    fn a_truncated_answer_is_not_saved() {
        let (mut db, id) = library();
        let db = Mutex::new(&mut db);
        let model = Model::new(usize::MAX);
        let kept = Checkpointed::new(&model, &db, &id);
        let response = |stop: &str, text: &str| LlmResponse {
            blocks: vec![AnnotatedBlock {
                text: text.into(),
                citations: vec![],
            }],
            stop_reason: Some(stop.into()),
            usage: Usage::default(),
        };
        kept.save("p:cut", &response("max_tokens", "half a sen"));
        kept.save("p:blank", &response("end_turn", " \n"));
        kept.save("p:whole", &response("end_turn", "A sentence."));
        assert!(kept.saved("p:cut").is_none());
        assert!(kept.saved("p:blank").is_none());
        assert_eq!(kept.saved("p:whole").unwrap().text(), "A sentence.");
    }

    #[test]
    fn deleting_the_meeting_deletes_its_answers_and_a_late_one_is_dropped() {
        let (mut db, id) = library();
        run(&mut db, &id, &Model::new(4), &meeting(None)).unwrap_err();
        db.delete_meeting(&id).unwrap();
        let count = |db: &Db| -> i64 {
            db.conn()
                .query_row("SELECT count(*) FROM summary_checkpoints", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(count(&db), 0);
        // The run was still going when the meeting went.
        let _ = run(&mut db, &id, &Model::new(2), &meeting(None));
        assert_eq!(count(&db), 0);
    }
}
