//! The glue between the library and the summarisation pipeline.
//!
//! `fotw-summarize` has 157 tests covering the pipeline itself. None of them
//! can reach *this*: loading segments back out of SQLite, rebuilding the
//! document, and versioning the result. That is where the seams are, and
//! every bug found in this project so far has lived in a seam rather than in
//! a component.

use std::sync::Arc;

use fotw_secrets::{InMemoryKeyStore, SecretString};
use fotw_store::{Db, DbKey};
use fotw_stt::{Source, TimestampSource, TranscriptSegment};
use fotw_summarize::template::{Template, TemplateSet};
use fotw_summarize::testing::MockTransport;
use fotwd::engine::Engine;
use fotwd::persist;
use fotwd::session::{LegBuffers, SessionOutcome};
use fotwd::summarize;

struct ChangePolicyDuringReply {
    mock: MockTransport,
    writer: std::sync::Mutex<Db>,
    restore: bool,
    destination: &'static str,
    original: String,
}

impl fotw_summarize::HttpTransport for ChangePolicyDuringReply {
    fn post<'a>(
        &'a self,
        request: fotw_summarize::HttpRequest,
    ) -> fotw_summarize::transport::BoxFuture<
        'a,
        Result<fotw_summarize::HttpResponse, fotw_summarize::SummarizeError>,
    > {
        Box::pin(async move {
            let response = self.mock.post(request).await?;
            if self.mock.call_count() == 1 {
                let mut writer = self.writer.lock().unwrap();
                writer
                    .put_setting(
                        "summarize",
                        &serde_json::json!({"policy": self.destination}).to_string(),
                    )
                    .unwrap();
                if self.restore {
                    writer.put_setting("summarize", &self.original).unwrap();
                }
            }
            Ok(response)
        })
    }
}

#[tokio::test]
async fn policy_changes_during_prose_prevent_extraction_and_preserve_the_previous_summary() {
    check_policy_change("off", false).await;
}

#[tokio::test]
async fn changing_policy_off_and_back_does_not_revive_an_old_job() {
    check_policy_change("off", true).await;
}

#[tokio::test]
async fn switching_to_local_only_during_hosted_prose_fences_hosted_extraction() {
    check_policy_change("local_only", false).await;
}

async fn check_policy_change(destination: &'static str, restore: bool) {
    let dir = tmpdir(&format!("policy-reply-{destination}-{restore}"));
    let mut db = db_at(&dir);
    let id = seeded_meeting(&mut db, &dir);
    let old = db
        .meetings()
        .insert_summary(
            &id,
            fotw_store::NewSummary {
                transcript_id: None,
                provider: "fixture".into(),
                model: "fixture".into(),
                prompt_hash: "fixture".into(),
                map_reduced: None,
                body_md: "Keep the previous valid summary".into(),
                coverage: None,
                input_tokens: None,
                output_tokens: None,
                cost_micros: None,
                sources: None,
                template_id: None,
                origin_device_id: "fixture".into(),
            },
        )
        .unwrap();
    let original = r#"{"policy":"anthropic","acknowledged_egress":true}"#.to_owned();
    db.put_setting("summarize", &original).unwrap();
    let response = |text: &str| serde_json::json!({"content":[{"type":"text","text":text}],"usage":{"input_tokens":100,"output_tokens":10},"stop_reason":"end_turn"});
    let transport = Arc::new(ChangePolicyDuringReply {
            mock: MockTransport::new()
                .with_json(response("Numbers were above target."))
                .with_json(response(r#"{"action_items":[],"decisions":[],"open_questions":[],"follow_ups":[],"topics":[]}"#)),
            writer: std::sync::Mutex::new(db_at(&dir)), restore, destination, original,
        });
    let result = summarize::summarize_meeting_with(
        &mut db,
        &anthropic(),
        &id,
        &general(),
        Arc::clone(&transport),
    )
    .await;
    assert_eq!(
        transport.mock.call_count(),
        1,
        "a captured engine sent another request after the policy changed (restore={restore})"
    );
    assert!(result.is_err(), "stale generated output must be refused");
    assert_eq!(
        db.meetings().current_summary(&id).unwrap().unwrap().id,
        old.id
    );
}

/// Saves a summary as a Talk session's `save_summary` would, from another
/// connection, while the pipeline's first request is in flight.
struct SteerDuringReply {
    mock: MockTransport,
    writer: std::sync::Mutex<Db>,
    meeting: String,
}

impl fotw_summarize::HttpTransport for SteerDuringReply {
    fn post<'a>(
        &'a self,
        request: fotw_summarize::HttpRequest,
    ) -> fotw_summarize::transport::BoxFuture<
        'a,
        Result<fotw_summarize::HttpResponse, fotw_summarize::SummarizeError>,
    > {
        Box::pin(async move {
            let response = self.mock.post(request).await?;
            if self.mock.call_count() == 1 {
                self.writer
                    .lock()
                    .unwrap()
                    .meetings()
                    .insert_summary(
                        &self.meeting,
                        fotw_store::NewSummary {
                            transcript_id: None,
                            provider: fotw_store::AGENT_SESSION_PROVIDER.into(),
                            model: "claude-code".into(),
                            prompt_hash: String::new(),
                            map_reduced: None,
                            body_md: "Steered in Talk".into(),
                            coverage: None,
                            input_tokens: None,
                            output_tokens: None,
                            cost_micros: None,
                            sources: None,
                            template_id: None,
                            origin_device_id: "local".into(),
                        },
                    )
                    .unwrap();
            }
            Ok(response)
        })
    }
}

/// #372 D11: a summary steered in a Talk session while enrichment ran is not
/// demoted when the enrichment's own summary arrives.
#[tokio::test]
async fn a_generated_summary_yields_to_one_steered_while_it_ran() {
    let dir = tmpdir("steer-during-reply");
    let mut db = db_at(&dir);
    let id = seeded_meeting(&mut db, &dir);
    db.put_setting(
        "summarize",
        r#"{"policy":"anthropic","acknowledged_egress":true}"#,
    )
    .unwrap();
    let response = |text: &str| serde_json::json!({"content":[{"type":"text","text":text}],"usage":{"input_tokens":100,"output_tokens":10},"stop_reason":"end_turn"});
    let transport = Arc::new(SteerDuringReply {
        mock: MockTransport::new()
            .with_json(response("Numbers were above target."))
            .with_json(response(r#"{"action_items":[],"decisions":[],"open_questions":[],"follow_ups":[],"topics":[]}"#)),
        writer: std::sync::Mutex::new(db_at(&dir)),
        meeting: id.clone(),
    });
    let result = summarize::summarize_meeting_with(
        &mut db,
        &anthropic(),
        &id,
        &general(),
        Arc::clone(&transport),
    )
    .await;
    assert!(
        matches!(
            result,
            Err(summarize::SummarizeRunError::Store(
                fotw_store::StoreError::SupersededByAgent
            ))
        ),
        "got {result:?}"
    );
    let current = db.meetings().current_summary(&id).unwrap().unwrap();
    assert_eq!(current.body_md, "Steered in Talk");
    assert_eq!(current.provider, fotw_store::AGENT_SESSION_PROVIDER);
}

#[tokio::test]
async fn a_queued_engine_cannot_revive_after_policy_changes_before_its_first_call() {
    use fotw_secrets::{KeyStore, Provider, SecretKey};
    let dir = tmpdir("queued-policy");
    let mut db = db_at(&dir);
    let id = seeded_meeting(&mut db, &dir);
    let settings = r#"{"policy":"anthropic","acknowledged_egress":true}"#;
    db.put_setting("summarize", settings).unwrap();
    let store = InMemoryKeyStore::new();
    store
        .set(
            SecretKey::ApiKey(Provider::Anthropic),
            &SecretString::new("fixture-key"),
        )
        .unwrap();
    let engine = fotwd::engine::resolve_engine(&store, &db).unwrap();
    db.put_setting("summarize", r#"{"policy":"off"}"#).unwrap();
    db.put_setting("summarize", settings).unwrap();
    let transport = Arc::new(MockTransport::new());
    let result = summarize::summarize_meeting_with(
        &mut db,
        &engine,
        &id,
        &general(),
        Arc::clone(&transport),
    )
    .await;
    assert_eq!(
        transport.call_count(),
        0,
        "a queued engine must retain its original policy generation"
    );
    assert!(result.is_err());
}

struct NeverReply {
    entered: tokio::sync::Notify,
    dropped: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl fotw_summarize::HttpTransport for NeverReply {
    fn post<'a>(
        &'a self,
        _request: fotw_summarize::HttpRequest,
    ) -> fotw_summarize::transport::BoxFuture<
        'a,
        Result<fotw_summarize::HttpResponse, fotw_summarize::SummarizeError>,
    > {
        Box::pin(async move {
            struct OnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);
            impl Drop for OnDrop {
                fn drop(&mut self) {
                    self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
            let _drop = OnDrop(Arc::clone(&self.dropped));
            self.entered.notify_one();
            std::future::pending().await
        })
    }
}

#[tokio::test]
async fn a_policy_change_cancels_waiting_for_an_unresponsive_provider_within_one_second() {
    let dir = tmpdir("waiting-policy");
    let mut db = db_at(&dir);
    let id = seeded_meeting(&mut db, &dir);
    let mut writer = db_at(&dir);
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let transport = Arc::new(NeverReply {
        entered: tokio::sync::Notify::new(),
        dropped: Arc::clone(&dropped),
    });
    let engine = anthropic();
    let template = general();
    let work = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        summarize::summarize_meeting_with(&mut db, &engine, &id, &template, Arc::clone(&transport)),
    );
    let change = async {
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            transport.entered.notified(),
        )
        .await
        .expect("fake provider must start");
        writer
            .put_setting("summarize", r#"{"policy":"off"}"#)
            .unwrap();
    };
    let (result, ()) = tokio::join!(work, change);
    assert!(
        result
            .expect("policy cancellation must not wait for the provider deadline")
            .is_err()
    );
    assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    assert!(db.meetings().current_summary(&id).unwrap().is_none());
}

fn tmpdir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("fotwd-sum-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn db_at(dir: &std::path::Path) -> Db {
    let path = dir.join("db.sqlite3");
    let new = !path.exists();
    let mut db = Db::open(path, &DbKey::from_bytes([0x11; 32])).unwrap();
    if new {
        // These pipeline fixtures deliberately choose their fake HTTP engine.
        // Reopening a writer must not overwrite a later policy change.
        db.put_setting(
            "summarize",
            r#"{"policy":"anthropic","acknowledged_egress":true}"#,
        )
        .unwrap();
    }
    db
}

/// The shipped `general` template (SUM-08). Deliberately a real one rather
/// than an empty body: the daemon never runs without a template, so a test
/// that passed an empty string would be exercising a configuration that does
/// not exist in the product.
fn general() -> Template {
    TemplateSet::builtin().get("general").unwrap().clone()
}

/// The API engine, already resolved.
///
/// Since #87 the engine is an argument to these functions rather than
/// something they go and find, so a test that wants the Anthropic arm says so
/// directly instead of seeding a keystore and hoping the resolver agrees.
/// Resolution itself has its own suite in `tests/engine.rs`.
fn anthropic() -> Engine {
    Engine::Anthropic {
        key: SecretString::new("test-key"),
        settings_version: None,
    }
}

fn seg(idx: u64, text: &str, start: u64) -> TranscriptSegment {
    TranscriptSegment {
        id: format!("seg-{idx}"),
        session_id: "s".into(),
        source: Source::System,
        speaker: Some("S0".into()),
        text: text.into(),
        start_ms: start,
        end_ms: start + 1_000,
        words: Vec::new(),
        confidence: Some(0.9),
        language: Some("en".into()),
        is_final: true,
        revision: 0,
        provider: "deepgram".into(),
        model: "nova-3".into(),
        timestamp_source: TimestampSource::Provider,
    }
}

fn seeded_meeting(db: &mut Db, dir: &std::path::Path) -> String {
    let outcome = SessionOutcome {
        dir: dir.to_path_buf(),
        started_at_ms: 0,
        capture_ended_at_ms: None,
        system_samples: 1_000,
        mic_samples: 0,
        system_buffers: LegBuffers {
            silent: 0,
            total: 10,
        },
        mic_buffers: None,
        system_dropped_samples: 0,
        mic_dropped_samples: 0,
        capture_warnings: None,
        segments: vec![
            seg(
                0,
                "The quarterly numbers came in above target this month.",
                0,
            ),
            seg(
                1,
                "Priya will follow up with the infra team by Friday.",
                1_000,
            ),
        ],
        stt_errors: Vec::new(),
        capture_lease: Default::default(),
    };
    persist::persist_session(db, &outcome, "Weekly sync").unwrap()
}

#[tokio::test]
async fn a_meeting_with_no_transcript_is_a_typed_error_not_a_crash() {
    let dir = tmpdir("notranscript");
    let mut db = db_at(&dir);

    let outcome = SessionOutcome {
        dir: dir.to_path_buf(),
        ..Default::default()
    };
    let id = persist::persist_session(&mut db, &outcome, "No transcript").unwrap();

    let err = summarize::summarize_meeting_with(
        &mut db,
        &anthropic(),
        &id,
        &general(),
        Arc::new(MockTransport::new()),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, summarize::SummarizeRunError::NoTranscript(_)));
}

/// Recording without an LLM key configured must leave the transcript intact
/// and say so, not fail in a way that suggests the meeting was damaged.
///
/// Asserted against `summarize_meeting` rather than `summarize_meeting_with`,
/// because that is where resolution lives since #87: the injected-transport
/// form is handed an engine and so has nothing left to fail to resolve. The
/// contract is unchanged and it is still `NoKey` — only the door it comes out
/// of moved. Nothing here reaches a network: the resolve fails before this
/// function builds a transport at all.
#[tokio::test]
async fn a_missing_key_is_reported_without_touching_the_transcript() {
    let dir = tmpdir("nokey");
    let mut db = db_at(&dir);
    let id = seeded_meeting(&mut db, &dir);
    let empty_store = InMemoryKeyStore::new();

    let err = summarize::summarize_meeting(&mut db, &empty_store, &id, &general())
        .await
        .unwrap_err();
    assert!(matches!(err, summarize::SummarizeRunError::NoKey));

    // The transcript is untouched and still queryable.
    let tid = persist::primary_transcript_id(&mut db, &id).unwrap();
    assert_eq!(db.meetings().transcript_text(&tid).unwrap().len(), 2);
    assert!(db.meetings().current_summary(&id).unwrap().is_none());
}

#[tokio::test]
async fn the_stored_transcript_reaches_the_provider_as_a_document() {
    let dir = tmpdir("roundtrip");
    let mut db = db_at(&dir);
    let id = seeded_meeting(&mut db, &dir);
    let engine = anthropic();

    let mock = Arc::new(MockTransport::new().with_json(serde_json::json!({
        "content": [{"type": "text", "text": "Numbers were above target."}],
        "usage": {"input_tokens": 100, "output_tokens": 20},
        "stop_reason": "end_turn"
    })));

    // Only one response is queued, so Call B runs out of mock and fails at the
    // transport — still a hard failure after #75, which softened only a schema
    // violation. What matters here is that the text made it out of SQLite and
    // into a request body at all.
    let _ = summarize::summarize_meeting_with(&mut db, &engine, &id, &general(), Arc::clone(&mock))
        .await;

    assert!(mock.call_count() > 0, "no request was made");
    let body = mock.request(0).body.to_string();
    assert!(
        body.contains("quarterly numbers"),
        "the stored transcript did not reach the request body"
    );
    assert!(
        body.contains("Priya"),
        "only the first segment reached the request body"
    );
    // The key must be in the header, and it must be Anthropic's header, not a
    // bearer token — a detail my own brief originally had wrong.
    let headers = mock.request(0).headers;
    assert!(
        headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-api-key")),
        "expected x-api-key, got {headers:?}"
    );
}

#[tokio::test]
async fn the_request_never_carries_both_citations_and_a_structured_format() {
    let dir = tmpdir("mutex");
    let mut db = db_at(&dir);
    let id = seeded_meeting(&mut db, &dir);
    let engine = anthropic();

    let mock = Arc::new(MockTransport::new().with_json(serde_json::json!({
        "content": [{"type": "text", "text": "x"}],
        "usage": {"input_tokens": 1, "output_tokens": 1},
        "stop_reason": "end_turn"
    })));
    let _ = summarize::summarize_meeting_with(&mut db, &engine, &id, &general(), Arc::clone(&mock))
        .await;

    // The predicate is `enabled == true`, not the mere presence of the key:
    // Call B sends `citations: {enabled: false}` explicitly, so a substring
    // check would flag correct code. Getting this wrong is how a test ends up
    // failing on behaviour that is right.
    let mut checked = 0;
    for r in mock.requests() {
        let citations_on = r.body["messages"][0]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|b| b["citations"]["enabled"] == serde_json::json!(true));
        let format_set = !r.body["output_config"]["format"].is_null();
        assert!(
            !(citations_on && format_set),
            "spec 8.4: that combination is an HTTP 400. body: {}",
            r.body
        );
        checked += 1;
    }
    assert!(
        checked > 0,
        "no requests were inspected — the test is vacuous"
    );
}

/// #75: a Call B answer the pipeline cannot parse must still leave a summary
/// row behind — the prose Call A already wrote, plus a note saying what is
/// missing from it. Before this, the meeting ended with no summary at all and
/// the reason went to a stderr nobody receives (#74).
#[tokio::test]
async fn an_unparseable_extraction_still_stores_a_summary_with_a_warning() {
    let dir = tmpdir("badextraction");
    let mut db = db_at(&dir);
    let id = seeded_meeting(&mut db, &dir);
    let engine = anthropic();

    let mock = Arc::new(
        MockTransport::new()
            .with_json(serde_json::json!({
                "content": [{"type": "text", "text": "Numbers were above target."}],
                "usage": {"input_tokens": 100, "output_tokens": 20},
                "stop_reason": "end_turn"
            }))
            .with_json(serde_json::json!({
                "content": [{"type": "text", "text": "I'm afraid I can't help with that."}],
                "usage": {"input_tokens": 100, "output_tokens": 8},
                "stop_reason": "end_turn"
            })),
    );

    let outcome =
        summarize::summarize_meeting_with(&mut db, &engine, &id, &general(), Arc::clone(&mock))
            .await
            .expect("a summary with no items beats no summary");

    let stored = db
        .meetings()
        .current_summary(&id)
        .unwrap()
        .expect("the summary row was not written");
    assert_eq!(stored.map_reduced, Some(false));
    assert!(
        stored.body_md.contains("Numbers were above target"),
        "Call A's prose did not reach the store: {}",
        stored.body_md
    );
    assert!(
        stored.body_md.contains('>') && stored.body_md.to_lowercase().contains("action items"),
        "the stored markdown carries no admonition about the missing items: {}",
        stored.body_md
    );
    // Named, not merely non-empty: `LowGrounding` alone would satisfy that.
    assert!(
        outcome
            .warnings
            .iter()
            .any(|w| w.to_lowercase().contains("extraction")),
        "no warning named the extraction failure: {:?}",
        outcome.warnings
    );
}

/// #84: spec 8.6 sets a 0.7 citation-coverage threshold and `coverage::measure`
/// computes it on every run. Before this the number reached `SummaryOutcome`
/// and stopped there, so a summary citing none of its claims looked — in the
/// web pane, in the export, in `fotwd summarize`'s output — exactly like one
/// citing all of them.
#[tokio::test]
async fn a_weakly_grounded_summary_says_so_above_the_summary_itself() {
    let dir = tmpdir("lowgrounding");
    let mut db = db_at(&dir);
    let id = seeded_meeting(&mut db, &dir);
    let engine = anthropic();

    // A substantive claim (spec 8.6: over 12 words) carrying no citation, so
    // coverage measures 0 of 1 and the threshold is missed by the whole range.
    let mock = Arc::new(
        MockTransport::new()
            .with_json(serde_json::json!({
                "content": [{
                    "type": "text",
                    "text": "The quarterly numbers came in above target and the infra \
                             migration is scheduled to finish before the beta ships.",
                    "citations": []
                }],
                "usage": {"input_tokens": 100, "output_tokens": 20},
                "stop_reason": "end_turn"
            }))
            .with_json(serde_json::json!({
                "content": [{"type": "text", "text": "{\"action_items\":[],\"decisions\":[],\
                    \"open_questions\":[],\"follow_ups\":[],\"topics\":[]}"}],
                "usage": {"input_tokens": 100, "output_tokens": 8},
                "stop_reason": "end_turn"
            })),
    );

    let outcome =
        summarize::summarize_meeting_with(&mut db, &engine, &id, &general(), Arc::clone(&mock))
            .await
            .expect("a weakly grounded summary is still a summary");

    assert!(
        outcome.coverage < 0.7,
        "the fixture did not produce a weakly grounded summary: {}",
        outcome.coverage
    );
    assert!(
        outcome
            .warnings
            .iter()
            .any(|w| w.to_lowercase().contains("grounding")),
        "the measured coverage never became words: {:?}",
        outcome.warnings
    );

    let stored = db
        .meetings()
        .current_summary(&id)
        .unwrap()
        .expect("the summary row was not written");
    let banner = stored
        .body_md
        .find("low transcript grounding")
        .expect("spec 8.6's banner is nowhere the user reads the summary");
    let prose = stored
        .body_md
        .find("quarterly numbers")
        .expect("Call A's prose did not reach the store");
    // A banner is above the thing it is about. It also has to survive being
    // *shared*, which is what the banner asks the user to think twice about --
    // and what gets shared is `body_md`, not the pane it renders in.
    assert!(
        banner < prose,
        "the grounding caveat sits below the summary it qualifies: {}",
        stored.body_md
    );
}

#[tokio::test]
async fn anchored_notes_receive_only_their_own_meetings_capture_window() {
    let dir = tmpdir("note-context");
    let mut db = db_at(&dir);
    let base = SessionOutcome {
        dir: dir.clone(),
        started_at_ms: 1000,
        segments: vec![
            seg(0, "early excluded", 1_000),
            seg(1, "pricing window fixture", 180_000),
            seg(2, "late excluded", 400_000),
        ],
        ..SessionOutcome::default()
    };
    let id = persist::persist_session(&mut db, &base, "Context fixture").unwrap();
    db.meetings().finish(&id, 501_000).unwrap();
    db.save_note_document(
        &id,
        0,
        "pricing??",
        &[fotw_store::NoteAnchor::new(0, "pricing??", 180_000)],
    )
    .unwrap();
    let other = SessionOutcome {
        dir: dir.clone(),
        segments: vec![seg(3, "OTHER MEETING MUST NOT LEAK", 180_000)],
        ..SessionOutcome::default()
    };
    persist::persist_session(&mut db, &other, "Other fixture").unwrap();
    let mock = Arc::new(MockTransport::new());
    let _ = summarize::summarize_meeting_with(
        &mut db,
        &anthropic(),
        &id,
        &general(),
        Arc::clone(&mock),
    )
    .await;
    let request = mock.request(0).body;
    let text = request["messages"][0]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["text"].as_str())
        .find(|s| s.starts_with("The user's raw notes:"))
        .unwrap();
    let context: serde_json::Value =
        serde_json::from_str(text.strip_prefix("The user's raw notes:\n\n").unwrap())
            .expect("anchored context");
    assert_eq!(context["raw_notes"], "pricing??");
    assert_eq!(context["windows"][0]["start_ms"], 90_000);
    assert_eq!(context["windows"][0]["end_ms"], 270_000);
    assert!(text.contains("pricing window fixture"));
    assert!(!text.contains("early excluded"));
    assert!(!text.contains("late excluded"));
    assert!(!request.to_string().contains("OTHER MEETING MUST NOT LEAK"));
}

#[tokio::test]
async fn summary_calls_receive_saved_engine_limits_without_turning_metadata_into_evidence() {
    use fotw_store::{
        NewMeeting, NewSegment, SpeechCommit, SpeechEpoch, SpeechSegment, SpeechSource,
    };
    let mut db = Db::open_in_memory(&DbKey::from_bytes([0x11; 32])).unwrap();
    db.put_setting(
        "summarize",
        r#"{"policy":"anthropic","acknowledged_egress":true}"#,
    )
    .unwrap();
    let id = db
        .finalize_speech_capture(
            "summary-engine-fixture",
            NewMeeting::new("fixture", "UTC").started_at_ms(1000),
            3000,
            &[SpeechSource {
                source: "system".into(),
                epochs: vec![SpeechEpoch {
                    number: 0,
                    from_sample: 0,
                    provider: "whispercpp".into(),
                    model: "fixture-small.en".into(),
                    revision: Some("fixture-revision".into()),
                    capabilities: serde_json::json!({"diarization":"none","wordTimestamps":"none"}),
                    reason: None,
                }],
                commits: vec![SpeechCommit {
                    epoch: 0,
                    from_sample: 0,
                    through_sample: 32000,
                    segments: vec![SpeechSegment {
                        id: "summary-original".into(),
                        timestamp_source: "estimated".into(),
                        words: vec![],
                        row: NewSegment::new(0, 500, 1500, "We should ship this.")
                            .channel("system"),
                    }],
                }],
            }],
        )
        .unwrap();
    let response = |text: &str| serde_json::json!({"content":[{"type":"text","text":text}],"usage":{"input_tokens":100,"output_tokens":10},"stop_reason":"end_turn"});
    let mock = Arc::new(MockTransport::new().with_json(response("Ship this.")).with_json(response(r#"{"action_items":[],"decisions":[],"open_questions":[],"follow_ups":[],"topics":[]}"#)));
    summarize::summarize_meeting_with(&mut db, &anthropic(), &id, &general(), mock.clone())
        .await
        .unwrap();
    assert_eq!(mock.call_count(), 2);
    for request in mock.requests() {
        let content = request.body["messages"][0]["content"].as_array().unwrap();
        let instruction = content.last().unwrap()["text"].as_str().unwrap();
        assert!(
            instruction.contains("Recorded transcription metadata"),
            "{instruction}"
        );
        assert!(
            instruction.contains("fixture-small.en") && instruction.contains("fixture-revision"),
            "{instruction}"
        );
        assert!(
            instruction.contains("diarization") && instruction.contains("none"),
            "{instruction}"
        );
        assert!(instruction.contains("not spoken evidence"), "{instruction}");
        assert!(
            !request.body["system"]
                .to_string()
                .contains("fixture-small.en")
        );
        assert!(!content[0].to_string().contains("fixture-small.en"));
        assert!(content[0].to_string().contains("We should ship this."));
    }
}

#[tokio::test]
async fn a_fresh_library_refuses_an_injected_hosted_engine_before_any_request() {
    for remove_default in [false, true] {
        let dir = tmpdir(&format!("fresh-no-consent-{remove_default}"));
        let mut db = Db::open(dir.join("db.sqlite3"), &DbKey::from_bytes([0x11; 32])).unwrap();
        let id = seeded_meeting(&mut db, &dir);
        if remove_default {
            db.conn()
                .execute("DELETE FROM settings WHERE key='summarize'", [])
                .unwrap();
        }
        let transport = Arc::new(MockTransport::new());
        assert!(
            summarize::summarize_meeting_with(
                &mut db,
                &anthropic(),
                &id,
                &general(),
                Arc::clone(&transport)
            )
            .await
            .is_err()
        );
        assert_eq!(
            transport.call_count(),
            0,
            "fresh defaults must fence actual pipeline dispatch"
        );
        assert!(db.meetings().current_summary(&id).unwrap().is_none());
    }
}

struct ChangeMeetingDuringReply {
    mock: MockTransport,
    writer: std::sync::Mutex<Db>,
    meeting_id: String,
    field: &'static str,
}
impl fotw_summarize::HttpTransport for ChangeMeetingDuringReply {
    fn post<'a>(
        &'a self,
        request: fotw_summarize::HttpRequest,
    ) -> fotw_summarize::transport::BoxFuture<
        'a,
        Result<fotw_summarize::HttpResponse, fotw_summarize::SummarizeError>,
    > {
        Box::pin(async move {
            let response = self.mock.post(request).await?;
            if self.mock.call_count() == 1 {
                let db = self.writer.lock().unwrap();
                let sql = match self.field {
                    "notes" => "UPDATE notes SET body_md='Current user notes' WHERE meeting_id=?1",
                    "transcript" => {
                        "UPDATE segments SET text='Current edited transcript' WHERE meeting_id=?1"
                    }
                    _ => {
                        "UPDATE meetings SET title='User renamed the meeting',lamport=lamport+1 WHERE id=?1"
                    }
                };
                db.conn().execute(sql, [&self.meeting_id]).unwrap();
            }
            Ok(response)
        })
    }
}
fn seed_input_note(db: &Db, meeting_id: &str) {
    db.conn().execute("INSERT INTO notes(id,meeting_id,body_md,created_at,updated_at,origin_device_id) VALUES('input-fence-note',?1,'Original user notes',0,0,'fixture')",[meeting_id]).unwrap();
}
#[tokio::test]
async fn meeting_edits_during_prose_fence_extraction_and_preserve_old_results() {
    for field in ["notes", "transcript", "title"] {
        let dir = tmpdir(&format!("meeting-edit-{field}"));
        let mut db = db_at(&dir);
        let id = seeded_meeting(&mut db, &dir);
        seed_input_note(&db, &id);
        let old = db
            .meetings()
            .insert_summary(
                &id,
                fotw_store::NewSummary {
                    transcript_id: None,
                    provider: "fixture".into(),
                    model: "fixture".into(),
                    prompt_hash: "fixture".into(),
                    map_reduced: None,
                    body_md: "Previous valid summary".into(),
                    coverage: None,
                    input_tokens: None,
                    output_tokens: None,
                    cost_micros: None,
                    sources: None,
                    template_id: None,
                    origin_device_id: "fixture".into(),
                },
            )
            .unwrap();
        let response = |text: &str| serde_json::json!({"content":[{"type":"text","text":text}],"usage":{"input_tokens":100,"output_tokens":10},"stop_reason":"end_turn"});
        let transport=Arc::new(ChangeMeetingDuringReply {
            mock:MockTransport::new().with_json(response("Numbers were above target.")).with_json(response(r#"{"action_items":[],"decisions":[],"open_questions":[],"follow_ups":[],"topics":[]}"#)),
            writer:std::sync::Mutex::new(db_at(&dir)),meeting_id:id.clone(),field,
        });
        let result = summarize::summarize_meeting_with(
            &mut db,
            &anthropic(),
            &id,
            &general(),
            Arc::clone(&transport),
        )
        .await;
        assert!(result.is_err(), "{field}: stale content must be refused");
        assert_eq!(
            transport.mock.call_count(),
            1,
            "{field}: no extraction after an input edit"
        );
        assert_eq!(
            db.meetings().current_summary(&id).unwrap().unwrap().id,
            old.id
        );
        if field == "notes" {
            assert_eq!(db.note_document(&id).unwrap().body_md, "Current user notes");
        }
        if field == "title" {
            assert_eq!(
                db.meetings().get(&id).unwrap().title,
                "User renamed the meeting"
            );
        }
    }
}
#[tokio::test]
async fn meeting_edits_cancel_an_unresponsive_provider_without_waiting_for_its_deadline() {
    let dir = tmpdir("waiting-meeting-edit");
    let mut db = db_at(&dir);
    let id = seeded_meeting(&mut db, &dir);
    seed_input_note(&db, &id);
    let writer = db_at(&dir);
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let transport = Arc::new(NeverReply {
        entered: tokio::sync::Notify::new(),
        dropped: Arc::clone(&dropped),
    });
    let engine = anthropic();
    let template = general();
    let work = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        summarize::summarize_meeting_with(&mut db, &engine, &id, &template, Arc::clone(&transport)),
    );
    let change = async {
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            transport.entered.notified(),
        )
        .await
        .unwrap();
        writer
            .conn()
            .execute(
                "UPDATE notes SET body_md='Current user notes' WHERE meeting_id=?1",
                [&id],
            )
            .unwrap();
    };
    let (result, ()) = tokio::join!(work, change);
    assert!(
        result
            .expect("content edits must not wait for the provider's deadline")
            .is_err()
    );
    assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    assert!(db.meetings().current_summary(&id).unwrap().is_none());
}

#[tokio::test]
async fn a_title_reply_after_a_meeting_edit_is_rejected_and_keeps_the_current_title() {
    for field in ["notes", "transcript", "title"] {
        let dir = tmpdir(&format!("title-edit-{field}"));
        let mut db = db_at(&dir);
        let id = seeded_meeting(&mut db, &dir);
        seed_input_note(&db, &id);
        let previous_title = db.meetings().get(&id).unwrap().title;
        let response = serde_json::json!({"content":[{"type":"text","text":"Generated old title"}],"usage":{"input_tokens":100,"output_tokens":10},"stop_reason":"end_turn"});
        let transport = Arc::new(ChangeMeetingDuringReply {
            mock: MockTransport::new().with_json(response),
            writer: std::sync::Mutex::new(db_at(&dir)),
            meeting_id: id.clone(),
            field,
        });
        let result =
            summarize::title_meeting_with(&mut db, &anthropic(), &id, Arc::clone(&transport)).await;
        assert!(
            result.is_err(),
            "{field}: a stale title must not be returned for publication"
        );
        assert_eq!(transport.mock.call_count(), 1);
        assert_eq!(
            db.meetings().get(&id).unwrap().title,
            if field == "title" {
                "User renamed the meeting"
            } else {
                &previous_title
            }
        );
    }
}

/// #334: "blank engine output is saved as a successful summary".
///
/// The engine answers Call A (the prose) with nothing but whitespace and
/// Call B with an empty body. Nothing was written, so nothing may be stored:
/// the run must be an error and no summary version may exist. Before #334 the
/// pipeline turned the blank reply into one blank block, coverage over zero
/// claims read as 100% (so not even the grounding banner fired), the empty
/// extraction parsed as `Extraction::default()`, and a blank `body_md` was
/// inserted as version 1 and reported as success (enrichment then stamped it
/// `"ok"`).
#[tokio::test]
async fn a_blank_engine_reply_is_not_stored_as_a_successful_summary() {
    let dir = tmpdir("blankreply");
    let mut db = db_at(&dir);
    let id = seeded_meeting(&mut db, &dir);
    let engine = anthropic();

    let mock = Arc::new(
        MockTransport::new()
            .with_json(serde_json::json!({
                "content": [{"type": "text", "text": "  \n\t\n  "}],
                "usage": {"input_tokens": 100, "output_tokens": 3},
                "stop_reason": "end_turn"
            }))
            .with_json(serde_json::json!({
                "content": [{"type": "text", "text": ""}],
                "usage": {"input_tokens": 100, "output_tokens": 0},
                "stop_reason": "end_turn"
            })),
    );

    let result =
        summarize::summarize_meeting_with(&mut db, &engine, &id, &general(), Arc::clone(&mock))
            .await;
    let stored = db.meetings().current_summary(&id).unwrap();

    assert!(
        stored.is_none(),
        "a blank engine reply was saved as summary version {:?} with body {:?}",
        stored.as_ref().map(|s| s.version),
        stored.as_ref().map(|s| s.body_md.clone()),
    );
    assert!(
        result.is_err(),
        "a blank engine reply was reported as a successful summary: {:?}",
        result.map(|o| (o.version, o.markdown, o.coverage, o.warnings)),
    );
}

const EMPTY_EXTRACTION: &str =
    r#"{"action_items":[],"decisions":[],"open_questions":[],"follow_ups":[],"topics":[]}"#;

fn reply(text: &str) -> serde_json::Value {
    serde_json::json!({
        "content": [{"type": "text", "text": text}],
        "usage": {"input_tokens": 100, "output_tokens": 3},
        "stop_reason": "end_turn"
    })
}

/// #334, the other half: Call B answered properly, Call A did not. A valid
/// extraction does not make a blank document a summary, and the error is
/// the dedicated one, worded for the user who will read it.
#[tokio::test]
async fn a_blank_prose_reply_is_refused_even_when_extraction_is_valid() {
    let dir = tmpdir("blankprose-validb");
    let mut db = db_at(&dir);
    let id = seeded_meeting(&mut db, &dir);

    let mock = Arc::new(
        MockTransport::new()
            .with_json(reply("\n   \n"))
            .with_json(reply(EMPTY_EXTRACTION)),
    );
    let err = summarize::summarize_meeting_with(
        &mut db,
        &anthropic(),
        &id,
        &general(),
        Arc::clone(&mock),
    )
    .await
    .expect_err("a blank document is not a summary");

    assert!(
        matches!(
            err,
            summarize::SummarizeRunError::Pipeline(fotw_summarize::SummarizeError::EmptyResponse)
        ),
        "{err:?}"
    );
    let message = err.to_string();
    assert!(
        message.contains("empty reply") && message.contains("no summary was saved"),
        "{message}"
    );
    assert!(db.meetings().current_summary(&id).unwrap().is_none());
    assert_eq!(
        mock.call_count(),
        1,
        "extraction was paid for after the prose came back blank"
    );
}

/// #334: regenerating must never let a blank reply bury a good summary. The
/// previous version stays current, and no new version is minted.
#[tokio::test]
async fn a_blank_reply_keeps_the_previous_good_summary_current() {
    let dir = tmpdir("blank-keeps-previous");
    let mut db = db_at(&dir);
    let id = seeded_meeting(&mut db, &dir);

    let good = Arc::new(
        MockTransport::new()
            .with_json(reply("The quarterly numbers came in above target."))
            .with_json(reply(EMPTY_EXTRACTION)),
    );
    let first = summarize::summarize_meeting_with(&mut db, &anthropic(), &id, &general(), good)
        .await
        .expect("the first run is a real summary");

    let blank = Arc::new(
        MockTransport::new()
            .with_json(reply("  \t "))
            .with_json(reply(EMPTY_EXTRACTION)),
    );
    let result =
        summarize::summarize_meeting_with(&mut db, &anthropic(), &id, &general(), blank).await;
    assert!(result.is_err(), "the blank regenerate reported success");

    let current = db
        .meetings()
        .current_summary(&id)
        .unwrap()
        .expect("the previous summary disappeared");
    assert_eq!(current.version, first.version, "a new version was minted");
    assert!(
        current.body_md.contains("quarterly numbers"),
        "the current summary is no longer the good one: {:?}",
        current.body_md
    );
}

/// A library meeting with one primary transcript holding `text`.
fn library_meeting(db: &mut Db, title: &str, text: &str) -> String {
    let mut meeting = fotw_store::NewMeeting::new("fixture-device", "UTC");
    meeting.title = title.into();
    meeting.started_at_ms = 0;
    let id = db.meetings().create(meeting).unwrap();
    let transcript = db
        .meetings()
        .create_transcript(&id, "deepgram", "nova-3", true)
        .unwrap();
    db.meetings()
        .append_segments(
            &transcript,
            &[fotw_store::NewSegment::new(0, 0, 1_000, text)],
        )
        .unwrap();
    db.meetings().finish(&id, 60_000).unwrap();
    db.meetings().set_state(&id, "ready").unwrap();
    id
}

/// #336: "a summary can be built from segments that belong to another
/// meeting". Since #343 the schema ties a segment's own `meeting_id` to its
/// transcript's meeting and migration 0013 repairs old rows; before either,
/// and before the importer checked, an archive (plain,
/// user-editable JSON by design) could write a segment that says it is
/// meeting B's but names meeting A's transcript. A library may already hold
/// such a row, so the reader must not treat B's words as A's: they would go
/// out in A's summary request, and so to A's attendees.
#[tokio::test]
async fn a_segment_owned_by_another_meeting_never_reaches_this_meetings_summary() {
    let dir = tmpdir("cross-meeting-segments");
    let mut db = db_at(&dir);
    let a = library_meeting(
        &mut db,
        "Budget review",
        "Alpha budget stays at forty thousand for the quarter.",
    );
    let b = library_meeting(
        &mut db,
        "Private one-on-one",
        "Bravo private compensation details for one person only.",
    );
    let a_transcript = db.meetings().primary_transcript_id(&a).unwrap().unwrap();

    // The row a pre-#336 import of a hand-edited archive accepted: still
    // meeting B's, but filed under A's transcript. The schema now refuses it,
    // so it is forced in with enforcement off; the reader filter stays as
    // defence in depth.
    db.conn()
        .execute_batch("PRAGMA foreign_keys = OFF")
        .unwrap();
    let moved = db
        .conn()
        .execute(
            "UPDATE segments SET transcript_id = ?1, idx = 1 WHERE meeting_id = ?2",
            [&a_transcript, &b],
        )
        .unwrap();
    db.conn().execute_batch("PRAGMA foreign_keys = ON").unwrap();
    assert_eq!(moved, 1);

    let mock = Arc::new(MockTransport::new().with_json(serde_json::json!({
        "content": [{"type": "text", "text": "Budget unchanged."}],
        "usage": {"input_tokens": 100, "output_tokens": 20},
        "stop_reason": "end_turn"
    })));
    let _ =
        summarize::summarize_meeting_with(&mut db, &anthropic(), &a, &general(), Arc::clone(&mock))
            .await;

    assert!(mock.call_count() > 0, "no summary request was made");
    let body = mock.request(0).body.to_string();
    assert!(
        body.contains("Alpha budget"),
        "meeting A's own transcript did not reach its summary request"
    );
    assert!(
        !body.contains("Bravo private compensation"),
        "meeting A's summary request carried a segment whose meeting_id is meeting B \
         ({b}); a cross-meeting segment reached the provider"
    );
}

#[tokio::test]
async fn an_unreadable_opt_out_keeps_invitee_names_out_of_summary_requests() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = db_at(dir.path());
    let id = seeded_meeting(&mut db, dir.path());
    let name = "Rafiya Lindqvist";
    let key = fotwd::invitees::ENABLED_KEY;
    fotwd::invitees::store_names(&mut db, &id, &[name.to_owned()]).unwrap();
    fotwd::invitees::set_enabled(&mut db, false).unwrap();
    assert_eq!(db.get_setting(key).unwrap().as_deref(), Some("false"));

    db.conn()
        .execute(
            "UPDATE settings SET value = CAST(?2 AS TEXT) WHERE key = ?1",
            (key, &b"false\xff"[..]),
        )
        .unwrap();
    assert!(db.get_setting(key).is_err());
    assert_eq!(fotwd::invitees::read(&db, &id).names, [name]);

    let reply = |text: &str| {
        serde_json::json!({
            "content": [{"type": "text", "text": text}],
            "usage": {"input_tokens": 100, "output_tokens": 20},
            "stop_reason": "end_turn"
        })
    };
    let mock = Arc::new(
        MockTransport::new()
            .with_json(reply("Numbers were above target."))
            .with_json(reply(
                r#"{"action_items":[],"decisions":[],"open_questions":[],"follow_ups":[],"topics":[]}"#,
            )),
    );
    let outcome = summarize::summarize_meeting_with(
        &mut db,
        &anthropic(),
        &id,
        &general(),
        Arc::clone(&mock),
    )
    .await
    .unwrap();

    assert!(mock.call_count() > 0, "no request was made");
    for (index, request) in mock.requests().iter().enumerate() {
        assert!(
            !request.body.to_string().contains(name),
            "summary request {index} carried an invitee spelling after the opt-out became unreadable"
        );
    }
    assert!(
        outcome
            .warnings
            .iter()
            .any(|message| message.contains("Invitee names are withheld")),
        "the command needs a warning in its summary result"
    );
}

#[tokio::test]
async fn refuses_a_title_template_selected_for_superseded_inputs() {
    let dir = tmpdir("stale-template-selection");
    let mut db = db_at(&dir);
    let id = seeded_meeting(&mut db, &dir);
    let set = TemplateSet::builtin();
    let selection = summarize::SelectedTemplate::for_title(&mut db, &id, &set)
        .unwrap()
        .unwrap();
    let mut writer = db_at(&dir);
    let title = writer.meetings().get(&id).unwrap().title;
    writer.meetings().set_title(&id, &title).unwrap();

    let response = |text: &str| {
        serde_json::json!({
            "content": [{"type": "text", "text": text}],
            "usage": {"input_tokens": 100, "output_tokens": 10},
            "stop_reason": "end_turn"
        })
    };
    let mock = Arc::new(MockTransport::new()
        .with_json(response("Numbers were above target."))
        .with_json(response(r#"{"action_items":[],"decisions":[],"open_questions":[],"follow_ups":[],"topics":[]}"#)));
    let result =
        summarize::summarize_meeting_with(&mut db, &anthropic(), &id, selection, mock.clone())
            .await;
    assert_eq!(mock.call_count(), 0);
    assert!(result.is_err());
    assert!(db.meetings().current_summary(&id).unwrap().is_none());
}

#[tokio::test]
async fn the_default_keeps_invitee_names_out_of_summary_requests() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = db_at(dir.path());
    let id = seeded_meeting(&mut db, dir.path());
    let name = "Rafiya Lindqvist";
    db.conn()
        .execute(
            "UPDATE segments SET text = ?2 WHERE meeting_id = ?1",
            (&id, format!("{name} said the numbers were above target.")),
        )
        .unwrap();
    fotwd::invitees::store_names(&mut db, &id, &[name.to_owned()]).unwrap();
    assert_eq!(fotwd::invitees::read(&db, &id).names, [name]);

    let reply = |text: &str| {
        serde_json::json!({
            "content": [{"type": "text", "text": text}],
            "usage": {"input_tokens": 100, "output_tokens": 20},
            "stop_reason": "end_turn"
        })
    };
    let mock = Arc::new(
        MockTransport::new()
            .with_json(reply("Numbers were above target."))
            .with_json(reply(
                r#"{"action_items":[],"decisions":[],"open_questions":[],"follow_ups":[],"topics":[]}"#,
            )),
    );
    summarize::summarize_meeting_with(&mut db, &anthropic(), &id, &general(), Arc::clone(&mock))
        .await
        .unwrap();

    assert!(mock.call_count() > 0, "no request was made");
    for (index, request) in mock.requests().iter().enumerate() {
        assert!(
            !request.body.to_string().contains(name),
            "summary request {index} carried an invitee spelling with the default setting"
        );
    }
}

/// Call A and Call B on two models, with the cache fields the API reports.
fn priced_replies() -> Arc<MockTransport> {
    let usage = |input, written, read, output| {
        serde_json::json!({
            "input_tokens": input, "cache_creation_input_tokens": written,
            "cache_read_input_tokens": read, "output_tokens": output,
        })
    };
    let reply = |text: &str, usage| {
        serde_json::json!({
            "content": [{"type": "text", "text": text}], "usage": usage, "stop_reason": "end_turn"
        })
    };
    Arc::new(
        MockTransport::new()
            .with_json(reply("Numbers were above target.", usage(1_000, 20_000, 0, 2_000)))
            .with_json(reply(
                r#"{"action_items":[],"decisions":[],"open_questions":[],"follow_ups":[],"topics":[]}"#,
                usage(500, 0, 10_000, 300),
            )),
    )
}

#[tokio::test]
async fn a_paid_summary_records_what_its_tokens_cost_at_list_price() {
    let dir = tmpdir("cost");
    let mut db = db_at(&dir);
    let id = seeded_meeting(&mut db, &dir);
    db.put_setting(
        "summarize",
        r#"{"policy":"anthropic","acknowledged_egress":true}"#,
    )
    .unwrap();
    for runs in 1..=2 {
        summarize::summarize_meeting_with(&mut db, &anthropic(), &id, &general(), priced_replies())
            .await
            .unwrap();
        // Call A on Opus 5: 1000 at $5, 20000 written to the cache at 1.25x,
        // 2000 out at $25 = $0.18. Call B on Sonnet 5: 500 at $2, 10000 read
        // at 0.1x, 300 out at $10 = $0.006.
        assert_eq!(
            db.meetings().cost_micros(&id).unwrap(),
            Some(186_000 * runs),
            "every version was paid for"
        );
        assert_eq!(db.model_spend_this_month().unwrap(), 186_000 * runs);
    }
    // The money stays spent when the meeting goes.
    db.delete_meeting(&id).unwrap();
    assert_eq!(db.model_spend_this_month().unwrap(), 372_000);
}

#[tokio::test]
async fn a_summary_stores_which_segments_each_line_cites() {
    let dir = tmpdir("sources");
    let mut db = db_at(&dir);
    let id = seeded_meeting(&mut db, &dir);
    db.put_setting(
        "summarize",
        r#"{"policy":"anthropic","acknowledged_egress":true}"#,
    )
    .unwrap();
    let ungrounded = "\nThis is the third week in a row that the very same blocker has come up again for the whole team.\nIt also came up in the planning session that several people said they had to miss last month.";
    let transport = Arc::new(
        MockTransport::new()
            .with_json(serde_json::json!({
                "content": [
                    {"type": "text", "text": "## Results\n"},
                    {"type": "text", "text": "Numbers were above target.", "citations": [{
                        "type": "content_block_location", "cited_text": "x", "document_index": 0,
                        "start_block_index": 0, "end_block_index": 1,
                    }]},
                    {"type": "text", "text": ungrounded},
                ],
                "usage": {"input_tokens": 1, "output_tokens": 1}, "stop_reason": "end_turn"
            }))
            .with_json(reply(
                r#"{"action_items":[],"decisions":[],"open_questions":[],"follow_ups":[],"topics":[]}"#,
            )),
    );
    summarize::summarize_meeting_with(&mut db, &anthropic(), &id, &general(), transport)
        .await
        .unwrap();
    let summary = db.meetings().current_summary(&id).unwrap().unwrap();
    // The low-grounding banner is above the document, so the lines moved.
    assert!(summary.body_md.starts_with("> [!WARNING]"));
    let transcript = db.meetings().primary_transcript_id(&id).unwrap().unwrap();
    let first: String = db
        .conn()
        .query_row(
            "SELECT id FROM segments WHERE transcript_id = ?1 ORDER BY start_ms LIMIT 1",
            [transcript],
            |r| r.get(0),
        )
        .unwrap();
    let lines: Vec<&str> = summary.body_md.split('\n').collect();
    let sources = summary.sources.unwrap();
    assert_eq!(lines[sources[0].line], "Numbers were above target.");
    assert_eq!(sources[0].segments, [first]);
    assert!(lines[sources[1].line].starts_with("This is the third week"));
    assert!(sources[1].segments.is_empty() && sources[2].segments.is_empty());
    assert_eq!(sources.len(), 3);
}

#[tokio::test]
async fn a_title_and_a_failed_summary_are_counted_because_they_were_billed() {
    let dir = tmpdir("cost-other");
    let mut db = db_at(&dir);
    let id = seeded_meeting(&mut db, &dir);
    db.put_setting(
        "summarize",
        r#"{"policy":"anthropic","acknowledged_egress":true}"#,
    )
    .unwrap();
    let billed = |text: &str, stop: &str| {
        serde_json::json!({
            "content": [{"type": "text", "text": text}], "stop_reason": stop,
            "usage": {"input_tokens": 1_000, "output_tokens": 100},
        })
    };
    let title = Arc::new(MockTransport::new().with_json(billed("Numbers review", "end_turn")));
    summarize::title_meeting_with(&mut db, &anthropic(), &id, title)
        .await
        .unwrap();
    // Haiku 4.5: 1000 in at $1, 100 out at $5.
    assert_eq!(db.meetings().cost_micros(&id).unwrap(), Some(1_500));

    // Call A ran out of room, so nothing is stored. It still cost 1000 in at
    // $5 and 100 out at $25 on Opus 5.
    let cut = Arc::new(MockTransport::new().with_json(billed("Half a", "max_tokens")));
    summarize::summarize_meeting_with(&mut db, &anthropic(), &id, &general(), cut)
        .await
        .unwrap_err();
    assert!(db.meetings().current_summary(&id).unwrap().is_none());
    assert_eq!(db.meetings().cost_micros(&id).unwrap(), Some(9_000));
    assert_eq!(db.model_spend_this_month().unwrap(), 9_000);
}

#[tokio::test]
async fn an_estimate_counts_the_exact_requests_and_generates_nothing() {
    let dir = tmpdir("estimate");
    let mut db = db_at(&dir);
    let id = seeded_meeting(&mut db, &dir);
    db.put_setting(
        "summarize",
        r#"{"policy":"anthropic","acknowledged_egress":true}"#,
    )
    .unwrap();
    let counter = Arc::new(
        MockTransport::new()
            .with_json(serde_json::json!({"input_tokens": 20_000}))
            .with_json(serde_json::json!({"input_tokens": 18_000})),
    );
    let estimate =
        summarize::estimate_summary(&mut db, &anthropic(), &id, &general(), Arc::clone(&counter))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(estimate.input_tokens, 38_000);
    // 20000 at $5 and 18000 at $2, both written to the cache at 1.25x, plus
    // the usual answers: 2000 at $25 and 500 at $10.
    assert_eq!(estimate.cost_micros, 125_000 + 45_000 + 50_000 + 5_000);
    assert!(estimate.max_cost_micros.unwrap() > estimate.cost_micros);
    assert_eq!(db.meetings().cost_micros(&id).unwrap(), None);

    // Counted by the provider, on the same bytes the run then sends.
    let run = priced_replies();
    summarize::summarize_meeting_with(&mut db, &anthropic(), &id, &general(), Arc::clone(&run))
        .await
        .unwrap();
    assert_eq!(counter.call_count(), 2);
    for (counted, sent) in counter.requests().iter().zip(run.requests()) {
        assert_eq!(counted.url, format!("{}/count_tokens", sent.url));
        for field in ["model", "system", "messages", "output_config"] {
            assert_eq!(counted.body[field], sent.body[field], "{field}");
        }
        // The counting endpoint refuses fields it does not know.
        assert!(counted.body.get("max_tokens").is_none());
    }
}

#[tokio::test]
async fn an_estimate_is_refused_like_the_run_would_be_and_absent_when_nothing_is_billed() {
    let dir = tmpdir("estimate-off");
    let mut db = db_at(&dir);
    let id = seeded_meeting(&mut db, &dir);
    db.put_setting("summarize", r#"{"policy":"off"}"#).unwrap();
    let mock = Arc::new(MockTransport::new());
    summarize::estimate_summary(&mut db, &anthropic(), &id, &general(), Arc::clone(&mock))
        .await
        .unwrap_err();

    db.put_setting(
        "summarize",
        r#"{"policy":"claude_cli","acknowledged_egress":true}"#,
    )
    .unwrap();
    let cli = Engine::ClaudeCli {
        binary: "/does-not-exist".into(),
        settings_version: None,
    };
    let none = summarize::estimate_summary(&mut db, &cli, &id, &general(), Arc::clone(&mock))
        .await
        .unwrap();
    assert!(none.is_none(), "a subscription is not billed by the token");
    assert_eq!(mock.call_count(), 0, "nothing left this Mac");
}

#[tokio::test]
async fn a_summary_records_which_words_the_user_typed() {
    let dir = tmpdir("origin");
    let mut db = db_at(&dir);
    let id = seeded_meeting(&mut db, &dir);
    db.put_setting(
        "summarize",
        r#"{"policy":"anthropic","acknowledged_egress":true}"#,
    )
    .unwrap();
    db.meetings()
        .upsert_note(&id, "Q3 numbers\nask legal", &[])
        .unwrap();
    // No citations at all, so nothing may be called uncited.
    let transport = Arc::new(
        MockTransport::new()
            .with_json(reply(
                "## Q3 numbers\n- They were above target, and nobody had expected that so early in the whole of this quarter.\n- Ask legal: Dana will",
            ))
            .with_json(reply(
                r#"{"action_items":[],"decisions":[],"open_questions":[],"follow_ups":[],"topics":[]}"#,
            )),
    );
    summarize::summarize_meeting_with(&mut db, &anthropic(), &id, &general(), transport)
        .await
        .unwrap();
    let summary = db.meetings().current_summary(&id).unwrap().unwrap();
    let lines: Vec<&str> = summary.body_md.split('\n').collect();
    let sources = summary.sources.unwrap();
    let marked: Vec<_> = sources
        .iter()
        .map(|s| (lines[s.line], s.user_words, s.claim))
        .collect();
    assert_eq!(
        marked,
        [
            ("## Q3 numbers", 2, false),
            ("- Ask legal: Dana will", 2, false)
        ]
    );
}
