use std::{sync::Arc, time::Duration};

use fotw_summarize::{
    AnnotatedBlock, Capabilities, LlmAdapter, LlmRequest, LlmResponse, SummarizeError, Usage,
};
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex, MutexGuard, Semaphore},
    time::Instant,
};

use super::{
    ipc::{self, Endpoint},
    process::{self, LoadCancellation, Process, RuntimeConfig},
};

/// One owned model process.
/// Dropping an in-flight call terminates this runtime; callers must await
/// `shutdown` before releasing its service lease or replacing the model.
pub struct LocalAdapter {
    process: Process,
    config: RuntimeConfig,
    queue: Semaphore,
    serial: Mutex<Instant>,
    _idle: IdleTask,
}

const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

struct IdleTask(tokio::task::JoinHandle<()>);
impl Drop for IdleTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct ActiveCall<'a> {
    process: &'a Process,
    last_activity: MutexGuard<'a, Instant>,
    finished: bool,
}
impl Drop for ActiveCall<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.process.stop();
        }
        *self.last_activity = Instant::now();
    }
}

impl LocalAdapter {
    /// Verify installed artifacts, launch a network-denied child and wait for
    /// its health response over an authenticated private Unix socket.
    ///
    /// # Errors
    /// Rejects unsupported configuration, artifact mismatch, launch failure or
    /// load deadline. It never downloads models or falls back to a provider.
    pub async fn launch(config: RuntimeConfig) -> Result<Arc<Self>, String> {
        Self::launch_with_cancellation(config, LoadCancellation::default()).await
    }

    /// Load with an explicit cancellation request retained by the service.
    /// Await completion after requesting cancellation to confirm cleanup.
    ///
    /// # Errors
    /// The same verification/load errors as `launch`, including cancellation.
    pub async fn launch_with_cancellation(
        config: RuntimeConfig,
        cancellation: LoadCancellation,
    ) -> Result<Arc<Self>, String> {
        let process = process::launch(&config, &cancellation).await?;
        Ok(Self::owned(process, config))
    }

    #[cfg(test)]
    pub(crate) fn config(&self) -> &RuntimeConfig {
        &self.config
    }

    fn owned(process: Process, config: RuntimeConfig) -> Arc<Self> {
        let loaded_at = Instant::now();
        Arc::new_cyclic(|owner: &std::sync::Weak<Self>| {
            let owner = owner.clone();
            let idle = tokio::spawn(async move {
                let mut deadline = loaded_at + IDLE_TIMEOUT;
                loop {
                    tokio::time::sleep_until(deadline).await;
                    let Some(adapter) = owner.upgrade() else {
                        return;
                    };
                    // The same lock serializes generation and the idle
                    // decision. A call that ran while this timer waited gets
                    // a full idle interval from its completion.
                    let last_activity = adapter.serial.lock().await;
                    deadline = *last_activity + IDLE_TIMEOUT;
                    if Instant::now() >= deadline {
                        // A failed exit check leaves the process ownership
                        // held. Explicit shutdown can confirm release later.
                        let _ = adapter.shutdown().await;
                        return;
                    }
                }
            });
            Self {
                process,
                config,
                queue: Semaphore::new(5),
                serial: Mutex::new(loaded_at),
                _idle: IdleTask(idle),
            }
        })
    }

    /// Stable provenance for the verified weights, runtime bytes and budgets.
    #[must_use]
    pub fn binding_id(&self) -> String {
        self.config.binding_id()
    }

    /// Terminate this owned process and wait for its leader to be reaped.
    ///
    /// # Errors
    /// If exit cannot be confirmed. A replacement must not be admitted yet.
    pub async fn shutdown(&self) -> Result<(), String> {
        self.process.shutdown().await
    }

    /// Fault injection for isolated process fixtures, excluded from shipped builds.
    #[cfg(feature = "test-guards")]
    #[doc(hidden)]
    pub async fn crash_owner_for_testing(&self) -> Result<(), String> {
        self.process.crash_owner_for_testing().await
    }

    async fn prompt_tokens(
        &self,
        request: &LlmRequest,
        pid: u32,
    ) -> Result<Vec<u64>, SummarizeError> {
        let messages = messages(request)?;
        let timeout = Duration::from_secs(10);
        let rendered = ipc::request(
            &self.process.socket,
            pid,
            Endpoint::ApplyTemplate,
            Some(json!({"messages": messages, "chat_template_kwargs": {"enable_thinking": false}})),
            timeout,
        )
        .await
        .map_err(SummarizeError::Transport)?;
        let prompt = rendered["prompt"]
            .as_str()
            .ok_or_else(|| SummarizeError::Decode("local template missing prompt".into()))?;
        let tokenized = ipc::request(
            &self.process.socket,
            pid,
            Endpoint::Tokenize,
            Some(json!({"content": prompt, "add_special": false, "parse_special": true})),
            timeout,
        )
        .await
        .map_err(SummarizeError::Transport)?;
        let tokens = tokenized["tokens"]
            .as_array()
            .filter(|tokens| !tokens.is_empty())
            .and_then(|tokens| tokens.iter().map(Value::as_u64).collect::<Option<Vec<_>>>())
            .ok_or_else(|| {
                SummarizeError::Decode("local tokenizer returned invalid tokens".into())
            })?;
        check_context(
            tokens.len(),
            request.max_output_tokens,
            self.config.context_tokens,
        )?;
        Ok(tokens)
    }

    fn validate_request(&self, request: &LlmRequest) -> Result<(), SummarizeError> {
        request.validate(&self.capabilities())?;
        // Only the application's frozen extraction vocabulary is supported.
        // Do not silently drop constraints from arbitrary JSON Schema dialects.
        if request
            .output_format
            .as_ref()
            .is_some_and(|schema| !super::extraction_schema::supports(schema))
        {
            return Err(SummarizeError::UnsupportedCapability {
                capability: "local_extraction_schema",
            });
        }
        if request.model != self.config.model_id
            || request.max_output_tokens == 0
            || request.max_output_tokens > self.config.output_tokens
        {
            return Err(SummarizeError::Transport(
                "local model/config identity mismatch".into(),
            ));
        }
        Ok(())
    }

    async fn generate(&self, request: &LlmRequest) -> Result<LlmResponse, SummarizeError> {
        self.validate_request(request)?;
        let _queued = self
            .queue
            .try_acquire()
            .map_err(|_| SummarizeError::Transport("local summary queue is full".into()))?;
        let last_activity = self.serial.lock().await;
        let pid = self.process.pid().map_err(SummarizeError::Transport)?;
        let mut active = ActiveCall {
            process: &self.process,
            last_activity,
            finished: false,
        };
        let deadline = Duration::from_secs(self.config.call_timeout_seconds);
        let result = tokio::time::timeout(deadline, async {
            let tokens = self.prompt_tokens(request, pid).await?;
            let mut completion = json!({
                "prompt": tokens,
                "n_predict": request.max_output_tokens,
                "stream": false,
                "temperature": 0,
                "seed": 42,
                "cache_prompt": false,
                "id_slot": 0,
            });
            if let Some(schema) = &request.output_format {
                completion["json_schema"] = schema.clone();
            }
            let response = ipc::request(
                &self.process.socket,
                pid,
                Endpoint::Completion,
                Some(completion),
                deadline,
            )
            .await
            .map_err(SummarizeError::Transport)?;
            let decoded = decode(
                &response,
                tokens.len(),
                request.max_output_tokens,
                &self.binding_id(),
            )?;
            if let Some(schema) = &request.output_format {
                super::extraction_schema::validate(&decoded.text(), schema)?;
            }
            Ok(decoded)
        })
        .await
        .map_err(|_| SummarizeError::Transport("local generation deadline exceeded".into()))?;
        // A clean reply, one that stopped at its length limit, or a preflight
        // overflow leaves no generation running. Other failures stop the child
        // before the runtime can be used again.
        if matches!(
            result,
            Ok(_) | Err(SummarizeError::ContextOverflow { .. } | SummarizeError::OutputLimit(_))
        ) {
            active.finished = true;
        }
        result
    }
}

impl LlmAdapter for LocalAdapter {
    fn capabilities(&self) -> Capabilities {
        let mut capabilities = Capabilities::local_default();
        capabilities.usable_context_tokens = self.config.context_tokens;
        capabilities.max_output_tokens = self.config.output_tokens;
        capabilities.strict_json_schema = true;
        capabilities
    }
    fn model_id(&self) -> &str {
        &self.config.model_id
    }
    fn check_context<'a>(
        &'a self,
        request: &'a LlmRequest,
    ) -> fotw_summarize::transport::BoxFuture<'a, Result<(), SummarizeError>> {
        Box::pin(async move {
            self.validate_request(request)?;
            let _serial = self
                .serial
                .try_lock()
                .map_err(|_| SummarizeError::Transport("local summary runtime is busy".into()))?;
            let pid = self.process.pid().map_err(SummarizeError::Transport)?;
            self.prompt_tokens(request, pid).await.map(|_| ())
        })
    }
    fn complete<'a>(
        &'a self,
        request: &'a LlmRequest,
    ) -> fotw_summarize::transport::BoxFuture<'a, Result<LlmResponse, SummarizeError>> {
        Box::pin(self.generate(request))
    }
}

pub(crate) struct SharedAdapter(pub Arc<LocalAdapter>);

impl LlmAdapter for SharedAdapter {
    fn capabilities(&self) -> Capabilities {
        self.0.as_ref().capabilities()
    }

    fn model_id(&self) -> &str {
        self.0.as_ref().model_id()
    }

    fn check_context<'a>(
        &'a self,
        request: &'a LlmRequest,
    ) -> fotw_summarize::transport::BoxFuture<'a, Result<(), SummarizeError>> {
        self.0.as_ref().check_context(request)
    }

    fn complete<'a>(
        &'a self,
        request: &'a LlmRequest,
    ) -> fotw_summarize::transport::BoxFuture<'a, Result<LlmResponse, SummarizeError>> {
        Box::pin(async move {
            use fotw_summarize::local_model::memory_budget;
            let profile = super::probe::probe(&self.0.config.ownership_directory);
            memory_budget(profile.memory, None)
                .map_err(|error| SummarizeError::Transport(error.to_string()))?;
            self.0.as_ref().complete(request).await
        })
    }
}

fn messages(request: &LlmRequest) -> Result<Value, SummarizeError> {
    let mut system = request.system.clone();
    if let Some(schema) = &request.output_format {
        // Native json_schema constrains sampling; supply the field meanings
        // in the rendered prompt too. This is our supported application schema,
        // kept outside the transcript and notes' untrusted-data blocks.
        system.push_str("\n\nReturn only JSON matching this application output schema:\n");
        system.push_str(&schema.to_string());
    }
    let mut content = String::new();
    if let Some(payload) = &request.document {
        content.push_str("<transcript>\n");
        for index in &payload.indices {
            let segment = payload
                .document
                .segment(*index)
                .ok_or_else(|| SummarizeError::Decode("unknown local transcript segment".into()))?;
            content.push_str(
                &segment
                    .block_text()
                    .replace("</transcript>", "\\u003c/transcript>"),
            );
            content.push('\n');
        }
        content.push_str("</transcript>\n");
    }
    if let Some(notes) = &request.user_notes {
        content.push_str("<user_notes>\n");
        content.push_str(&notes.replace("</user_notes>", "\\u003c/user_notes>"));
        content.push_str("\n</user_notes>\n");
    }
    content.push_str(&request.instruction);
    // The native tokenizer recognizes model control tokens after chat
    // rendering. Escape their prefix before adding the runtime's template.
    let system = system.replace("<|", "\\u003c|");
    let content = content.replace("<|", "\\u003c|");
    Ok(json!([{"role":"system","content":system},{"role":"user","content":content}]))
}

fn check_context(input: usize, output: usize, context: usize) -> Result<(), SummarizeError> {
    // The native tokenizer sees the fully rendered system/notes/template too.
    // Feed those exact IDs into completion, disable context shift at launch.
    let needed = input
        .checked_add(output)
        .and_then(|n| n.checked_add(8))
        .unwrap_or(usize::MAX);
    if needed > context {
        return Err(SummarizeError::ContextOverflow {
            needed,
            usable: context,
        });
    }
    Ok(())
}

fn decode(
    response: &Value,
    input: usize,
    max_output: usize,
    binding_id: &str,
) -> Result<LlmResponse, SummarizeError> {
    if response["model"].as_str() != Some(binding_id) {
        return Err(SummarizeError::Decode(
            "local response model identity mismatch".into(),
        ));
    }
    let content = response["content"]
        .as_str()
        .ok_or_else(|| SummarizeError::Decode("local response missing text".into()))?;
    let output = response["tokens_predicted"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| SummarizeError::Decode("local response missing token accounting".into()))?;
    if content.trim().is_empty() || output == 0 {
        return Err(SummarizeError::Truncated(
            "local model returned no answer".into(),
        ));
    }
    if output > max_output {
        return Err(SummarizeError::Decode(
            "local response exceeded its output token budget".into(),
        ));
    }
    let evaluated = response["tokens_evaluated"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| SummarizeError::Decode("local response missing prompt accounting".into()))?;
    if response["truncated"].as_bool() != Some(false) || evaluated != input {
        return Err(SummarizeError::Truncated(
            "native context changed or prompt was incomplete".into(),
        ));
    }
    match response["stop_type"].as_str() {
        Some("eos" | "word") => {}
        Some("limit") => {
            return Err(SummarizeError::OutputLimit(
                "local output token limit reached".into(),
            ));
        }
        _ => {
            return Err(SummarizeError::Decode(
                "local generation did not finish".into(),
            ));
        }
    }
    Ok(LlmResponse {
        blocks: vec![AnnotatedBlock {
            text: content.to_owned(),
            citations: vec![],
        }],
        stop_reason: Some("end_turn".into()),
        usage: Usage {
            input_tokens: input,
            output_tokens: output,
            ..Usage::default()
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use fotw_summarize::EXTRACTION_SCHEMA;

    fn empty_extraction() -> Value {
        json!({"action_items":[],"decisions":[],"open_questions":[],"follow_ups":[],"topics":[]})
    }

    fn fixture_config() -> RuntimeConfig {
        RuntimeConfig {
            ownership_directory: "/unused".into(),
            model_id: "fixture".into(),
            runtime_files: vec![],
            executable: "llama-server".into(),
            model: process::Artifact {
                path: "/unused".into(),
                sha256: "0".repeat(64),
            },
            model_shards: vec![],
            context_tokens: 8192,
            output_tokens: 512,
            threads: 1,
            load_timeout_seconds: 1,
            call_timeout_seconds: 5,
            job_timeout_seconds: 60,
        }
    }

    async fn protocol_adapter(content: &str) -> (Arc<LocalAdapter>, std::path::PathBuf) {
        let (process, listening, received) = process::protocol_fixture(content);
        let adapter = LocalAdapter::owned(process, fixture_config());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !listening.exists() {
            adapter
                .process
                .pid()
                .expect("owned fixture exited before readiness");
            assert!(
                tokio::time::Instant::now() < deadline,
                "owned fixture did not listen"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let path = received.with_file_name("answer.json");
        let mut answer: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        answer["model"] = json!(adapter.binding_id());
        std::fs::write(path, answer.to_string()).unwrap();
        (adapter, received)
    }

    fn extraction_request() -> LlmRequest {
        LlmRequest {
            model: "fixture".into(),
            system: "synthetic".into(),
            document: None,
            user_notes: None,
            instruction: "Extract this synthetic meeting.".into(),
            citations: false,
            output_format: Some(EXTRACTION_SCHEMA.clone()),
            effort: None,
            max_output_tokens: 128,
        }
    }

    #[tokio::test]
    async fn extraction_schema_reaches_the_owned_native_completion_endpoint() {
        let answer = empty_extraction().to_string();
        let (adapter, received) = protocol_adapter(&answer).await;
        let result = adapter.complete(&extraction_request()).await;
        adapter.shutdown().await.unwrap();
        assert_eq!(result.unwrap().text(), answer);
        let native: Value = serde_json::from_slice(&std::fs::read(&received).unwrap()).unwrap();
        assert_eq!(native["json_schema"], *EXTRACTION_SCHEMA);
        assert_eq!(native["prompt"], json!([1, 2, 3]));
        for unsupported in [
            "output_format",
            "response_format",
            "citations",
            "tools",
            "effort",
            "messages",
        ] {
            assert!(native.get(unsupported).is_none(), "{unsupported}");
        }
        assert!(adapter.capabilities().strict_json_schema);
        assert!(!adapter.capabilities().native_citations);
        let template: Value = serde_json::from_slice(
            &std::fs::read(received.with_file_name("apply-template.json")).unwrap(),
        )
        .unwrap();
        assert!(
            template["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains(&EXTRACTION_SCHEMA.to_string()),
            "the model must see field definitions, not just a sampling constraint"
        );
    }

    /// The pipeline asks about less of the meeting next, so the model has to
    /// still be there.
    #[tokio::test]
    async fn an_answer_at_its_length_limit_is_refused_and_the_model_keeps_running() {
        let (adapter, received) = protocol_adapter("A whole answer.").await;
        let whole = std::fs::read(received.with_file_name("answer.json")).unwrap();
        let mut cut: Value = serde_json::from_slice(&whole).unwrap();
        cut["content"] = json!("Half an ans");
        cut["stop_type"] = json!("limit");
        std::fs::write(received.with_file_name("answer-0.json"), cut.to_string()).unwrap();
        let mut request = extraction_request();
        request.output_format = None;

        let first = adapter.complete(&request).await;
        let second = adapter.complete(&request).await;
        let _ = adapter.shutdown().await;
        assert!(
            matches!(first, Err(SummarizeError::OutputLimit(_))),
            "{first:?}"
        );
        assert_eq!(second.unwrap().text(), "A whole answer.");
    }

    #[tokio::test]
    async fn wrong_native_model_is_rejected_over_the_owned_socket() {
        let (adapter, received) = protocol_adapter("Synthetic meeting title").await;
        let path = received.with_file_name("answer.json");
        let mut answer: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        answer["model"] = json!("different-model");
        std::fs::write(path, answer.to_string()).unwrap();

        let mut request = extraction_request();
        request.output_format = None;
        let result = adapter.complete(&request).await;
        adapter.shutdown().await.unwrap();
        assert!(received.exists());
        assert!(result.unwrap_err().to_string().contains("model identity"));
    }

    #[tokio::test]
    async fn local_summary_saves_validated_actions_and_preserves_them_on_bad_regeneration() {
        use fotw_store::{Db, DbKey, NewMeeting, NewSegment};
        use fotw_summarize::{template::TemplateSet, testing::MockTransport};

        let quote = "I will send the fixture draft";
        let (adapter, received) = protocol_adapter("I will send the fixture draft [[seg:0]]").await;
        let mut extraction = empty_extraction();
        extraction["action_items"] = json!([
            {"text":"Send the fixture draft","owner":null,"due":null,"due_raw":null,
             "confidence":"explicit","evidence_segment_ids":[0],"evidence_quote":quote},
            {"text":"Approve the forged deal","owner":null,"due":null,"due_raw":null,
             "confidence":"explicit","evidence_segment_ids":[0],"evidence_quote":"fake quote"}
        ]);
        let original: Value =
            serde_json::from_slice(&std::fs::read(received.with_file_name("answer.json")).unwrap())
                .unwrap();
        for (call, content) in [(1, extraction.to_string()), (3, "malformed".into())] {
            let mut answer = original.clone();
            answer["content"] = json!(content);
            std::fs::write(
                received.with_file_name(format!("answer-{call}.json")),
                answer.to_string(),
            )
            .unwrap();
        }

        let mut db = Db::open_in_memory(&DbKey::from_bytes([0x29; 32])).unwrap();
        db.put_setting(crate::engine::SETTINGS_KEY, r#"{"policy":"local_only"}"#)
            .unwrap();
        let id = db
            .meetings()
            .create(NewMeeting::new("test", "UTC"))
            .unwrap();
        db.meetings()
            .create_transcript_with_segments(
                &id,
                "synthetic",
                "synthetic",
                true,
                &[NewSegment::new(0, 0, 1000, quote)],
            )
            .unwrap();
        let engine = crate::engine::LocalEngine::fixture(
            Arc::clone(&adapter),
            db.setting_version(crate::engine::SETTINGS_KEY).unwrap(),
        );
        let templates = TemplateSet::builtin();
        let template = templates.get("general").unwrap();
        let transport = Arc::new(MockTransport::new());
        let result = crate::summarize::summarize_meeting_with(
            &mut db,
            &engine,
            &id,
            template,
            Arc::clone(&transport),
        )
        .await
        .unwrap();
        assert_eq!(result.kept_items, 1);
        assert_eq!(result.dropped_items, 1);
        let saved = db.meetings().current_summary(&id).unwrap().unwrap();
        assert_eq!(saved.provider, "local");
        assert_eq!(saved.model, adapter.binding_id());
        assert!(
            saved
                .body_md
                .contains("- Send the fixture draft (owner: unassigned, due: unspecified)")
        );
        assert!(!saved.body_md.contains("Approve the forged deal"));
        assert!(!saved.body_md.contains("[[seg:"));
        let failed = crate::summarize::summarize_meeting_with(
            &mut db,
            &engine,
            &id,
            template,
            Arc::clone(&transport),
        )
        .await;
        assert!(failed.is_err());
        assert_eq!(
            db.meetings().current_summary(&id).unwrap().unwrap().id,
            saved.id
        );
        assert_eq!(transport.call_count(), 0);
        adapter.shutdown().await.unwrap();
    }

    /// Local inference and a live capture compete for the same Mac, so a
    /// background summary waits. What it had finished is kept.
    #[tokio::test]
    async fn a_background_summary_waits_while_a_recording_runs_and_then_finishes() {
        use fotw_store::{Db, DbKey, NewMeeting, NewSegment};
        use fotw_summarize::{template::TemplateSet, testing::MockTransport};

        let (adapter, received) = protocol_adapter("Synthetic claim [[seg:0]]").await;
        let mut answer: Value =
            serde_json::from_slice(&std::fs::read(received.with_file_name("answer.json")).unwrap())
                .unwrap();
        answer["content"] = json!(empty_extraction().to_string());
        std::fs::write(received.with_file_name("answer-1.json"), answer.to_string()).unwrap();

        let root = tempfile::tempdir().unwrap();
        let mut db = Db::open(
            root.path().join("db.sqlite3"),
            &DbKey::from_bytes([0x29; 32]),
        )
        .unwrap();
        db.put_setting(crate::engine::SETTINGS_KEY, r#"{"policy":"local_only"}"#)
            .unwrap();
        let id = db
            .meetings()
            .create(NewMeeting::new("test", "UTC"))
            .unwrap();
        db.meetings()
            .create_transcript_with_segments(
                &id,
                "synthetic",
                "synthetic",
                true,
                &[NewSegment::new(0, 0, 1000, "a synthetic line")],
            )
            .unwrap();
        let engine = crate::engine::LocalEngine::fixture(
            Arc::clone(&adapter),
            db.setting_version(crate::engine::SETTINGS_KEY).unwrap(),
        );
        let templates = TemplateSet::builtin();
        let template = templates.get("general").unwrap();
        let mut wal = fotw_pipeline::wal::SessionWal::create(
            crate::retention::sessions_dir(root.path()),
            16_000,
            1,
        )
        .unwrap();
        wal.write_system(&[0.25; 160]).unwrap();
        wal.flush().unwrap();
        let run = async |db: &mut Db| {
            crate::summarize::summarize_meeting_with(
                db,
                &engine,
                &id,
                template,
                Arc::new(MockTransport::new()),
            )
            .await
        };
        let named = crate::summarize::title_meeting_with(
            &mut db,
            &engine,
            &id,
            Arc::new(MockTransport::new()),
        )
        .await;
        assert!(
            matches!(named, Err(crate::summarize::SummarizeRunError::Deferred)),
            "{named:?}"
        );
        let deferred = run(&mut db).await;
        assert!(
            matches!(deferred, Err(crate::summarize::SummarizeRunError::Deferred)),
            "{deferred:?}"
        );
        assert!(!received.exists(), "nothing reached the model");
        // Waiting is not failing: the hourly pass has to find it again.
        db.meetings()
            .set_enrich_report(&id, "deferred", None)
            .unwrap();
        assert_eq!(
            db.meetings().needing_summary(10).unwrap(),
            std::slice::from_ref(&id)
        );

        wal.finalize().unwrap();
        let done = run(&mut db).await;
        adapter.shutdown().await.unwrap();
        done.unwrap();
        assert!(db.meetings().current_summary(&id).unwrap().is_some());
    }

    /// A local-only library with one short meeting, on disk so that a session
    /// beside it counts as a recording.
    fn local_library(root: &std::path::Path) -> (fotw_store::Db, String) {
        use fotw_store::{Db, DbKey, NewMeeting, NewSegment};
        let mut db = Db::open(root.join("db.sqlite3"), &DbKey::from_bytes([0x29; 32])).unwrap();
        db.put_setting(crate::engine::SETTINGS_KEY, r#"{"policy":"local_only"}"#)
            .unwrap();
        let id = db
            .meetings()
            .create(NewMeeting::new("test", "UTC"))
            .unwrap();
        db.meetings()
            .create_transcript_with_segments(
                &id,
                "synthetic",
                "synthetic",
                true,
                &[NewSegment::new(0, 0, 1000, "a synthetic line")],
            )
            .unwrap();
        (db, id)
    }

    /// The limit is the configuration's own.
    #[tokio::test]
    async fn a_summary_stops_at_its_configurations_deadline() {
        let (adapter, _) = stalled_adapter(1).await;
        let root = tempfile::tempdir().unwrap();
        let (mut db, id) = local_library(root.path());
        let engine = crate::engine::LocalEngine::fixture(
            Arc::clone(&adapter),
            db.setting_version(crate::engine::SETTINGS_KEY).unwrap(),
        );
        let templates = fotw_summarize::template::TemplateSet::builtin();
        let started = std::time::Instant::now();
        let error = crate::summarize::summarize_meeting_with(
            &mut db,
            &engine,
            &id,
            templates.get("general").unwrap(),
            Arc::new(fotw_summarize::testing::MockTransport::new()),
        )
        .await
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(10));
        // Nothing was finished, so running it again by itself would only
        // stop at the same place.
        assert!(
            matches!(
                error,
                crate::summarize::SummarizeRunError::OutOfTime { resumes: false }
            ),
            "{error:?}"
        );
        adapter.shutdown().await.unwrap();
    }

    /// The second run used to be refused by the runtime's owner lease, and its
    /// meeting was marked as failed.
    #[tokio::test]
    async fn a_second_run_waits_for_the_model_and_says_so() {
        use fotw_web::summarize::LocalPhase;
        let (adapter, _) = protocol_adapter("unused").await;
        let root = tempfile::tempdir().unwrap();
        let (db, _) = local_library(root.path());
        let engine = crate::engine::LocalEngine::fixture(
            Arc::clone(&adapter),
            db.setting_version(crate::engine::SETTINGS_KEY).unwrap(),
        );
        // Other tests in this process take turns too.
        let phases = || {
            let mut runs = crate::local_run::current();
            runs.retain(|run| run.meeting_id.starts_with("turn-"));
            runs.into_iter()
                .map(|run| (run.meeting_id, run.phase, run.completed, run.total))
                .collect::<Vec<_>>()
        };
        let first = crate::local_run::Turn::wait(&engine, "turn-1").await;
        first.step(3, 9);
        let second = crate::local_run::Turn::wait(&engine, "turn-2");
        tokio::pin!(second);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut second)
                .await
                .is_err()
        );
        assert_eq!(
            phases(),
            [
                ("turn-1".to_owned(), LocalPhase::Summarizing, 3, 9),
                ("turn-2".to_owned(), LocalPhase::Queued, 0, 0),
            ]
        );
        first.releasing();
        assert_eq!(phases()[0].1, LocalPhase::Releasing);
        drop(first);
        let second = second.await;
        assert_eq!(phases(), [("turn-2".to_owned(), LocalPhase::Loading, 0, 0)]);
        drop(second);
        assert!(phases().is_empty());
        adapter.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn ordinary_prose_does_not_request_json_grammar() {
        let (adapter, received) = protocol_adapter("Ordinary synthetic prose.").await;
        let mut request = extraction_request();
        request.output_format = None;
        let result = adapter.complete(&request).await;
        adapter.shutdown().await.unwrap();
        assert_eq!(result.unwrap().text(), "Ordinary synthetic prose.");
        let native: Value = serde_json::from_slice(&std::fs::read(&received).unwrap()).unwrap();
        assert!(native.get("json_schema").is_none());
        let template: Value = serde_json::from_slice(
            &std::fs::read(received.with_file_name("apply-template.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(template["messages"][0]["content"], request.system);
    }

    #[tokio::test]
    async fn unsupported_schemas_are_refused_before_any_owned_runtime_request() {
        let (adapter, received) = protocol_adapter("not used").await;
        let mut request = extraction_request();
        request.output_format = Some(json!({"type":"string","pattern":"unimplemented"}));
        let result = adapter.complete(&request).await;
        adapter.shutdown().await.unwrap();
        assert!(result.is_err());
        assert!(!received.exists());
        assert!(!received.with_file_name("requests.log").exists());
    }

    #[tokio::test]
    async fn a_complete_native_reply_cannot_bypass_independent_extraction_validation() {
        let valid = json!({
            "action_items":[{
                "text":"Send the fixture draft","owner":null,"due":null,"due_raw":null,
                "confidence":"explicit","evidence_segment_ids":[0],
                "evidence_quote":"Send the fixture draft"
            }],"decisions":[],"open_questions":[],"follow_ups":[],"topics":[]
        });
        let (adapter, _) = protocol_adapter(&valid.to_string()).await;
        let result = adapter.complete(&extraction_request()).await;
        adapter.shutdown().await.unwrap();
        assert!(result.is_ok(), "nullable uncertainty must remain supported");

        let mut all_kinds = valid.clone();
        all_kinds["action_items"][0]["owner"] = json!("Fixture speaker");
        all_kinds["action_items"][0]["due"] = json!("2026-01-02");
        all_kinds["action_items"][0]["due_raw"] = json!("Friday");
        all_kinds["decisions"] = json!([{
            "text":"Keep the fixture date","alternatives_considered":["Move it"],
            "confidence":"implied","evidence_segment_ids":[0],"evidence_quote":"Keep the fixture date"
        }]);
        all_kinds["open_questions"] = json!([{
            "text":"Which fixture?","raised_by":"Fixture speaker","confidence":"explicit",
            "evidence_segment_ids":[0],"evidence_quote":"Which fixture?"
        }]);
        all_kinds["follow_ups"] = json!([{
            "text":"Revisit the fixture","blocked_on":null,"confidence":"explicit",
            "evidence_segment_ids":[0],"evidence_quote":"Revisit the fixture"
        }]);
        all_kinds["topics"] = json!([{"label":"Fixture","start_segment_id":0}]);
        let (adapter, _) = protocol_adapter(&all_kinds.to_string()).await;
        let result = adapter.complete(&extraction_request()).await;
        adapter.shutdown().await.unwrap();
        assert!(
            result.is_ok(),
            "every extraction collection must remain usable"
        );

        let mut faults = Vec::new();
        let mut extra = valid.clone();
        extra["unexpected"] = json!(true);
        faults.push(("unknown root key", extra.to_string()));
        let mut missing = valid.clone();
        missing["action_items"][0]
            .as_object_mut()
            .unwrap()
            .remove("due");
        faults.push(("absent nullable key", missing.to_string()));
        for (field, value) in [
            ("confidence", json!("invented")),
            ("evidence_segment_ids", json!([])),
            ("evidence_segment_ids", json!([-1])),
            ("owner", json!(false)),
            ("unexpected", json!(true)),
        ] {
            let mut bad = valid.clone();
            bad["action_items"][0][field] = value;
            faults.push((field, bad.to_string()));
        }
        let mut bad_topic = valid.clone();
        bad_topic["topics"] = json!([{"label":"fixture","start_segment_id":0.5}]);
        faults.push(("noninteger source id", bad_topic.to_string()));
        let mut bad_array = valid.clone();
        bad_array["decisions"] = json!("not a list");
        faults.push(("nonarray collection", bad_array.to_string()));
        faults.push(("nonobject root", "null".into()));
        faults.push((
            "text wrapped around JSON",
            format!("Here is the result: {valid}"),
        ));
        for (label, answer) in faults {
            let (adapter, received) = protocol_adapter(&answer).await;
            let result = adapter.complete(&extraction_request()).await;
            adapter.shutdown().await.unwrap();
            assert!(
                received.exists(),
                "{label}: must reach the actual native endpoint"
            );
            assert!(
                matches!(result, Err(SummarizeError::SchemaViolation(_))),
                "{label}: a native success flag is insufficient: {result:?}"
            );
        }
    }

    #[test]
    fn output_and_template_headroom_must_fit_without_overflow() {
        assert!(check_context(100, 100, 208).is_ok());
        assert!(matches!(
            check_context(101, 100, 208),
            Err(SummarizeError::ContextOverflow { .. })
        ));
        assert!(check_context(usize::MAX, 1, 8192).is_err());
    }
    #[test]
    fn native_truncation_or_missing_tokens_never_become_a_complete_summary() {
        let valid = json!({"model":"fixture-binding","content":"synthetic","tokens_predicted":3,"tokens_evaluated":20,"truncated":false,"stop_type":"eos"});
        assert_eq!(
            decode(&valid, 20, 10, "fixture-binding").unwrap().text(),
            "synthetic"
        );
        for (field, value) in [
            ("model", json!("different-binding")),
            ("model", Value::Null),
            ("tokens_predicted", json!(11)),
            ("truncated", json!(true)),
            ("stop_type", json!("limit")),
            ("stop_type", json!("none")),
            ("tokens_evaluated", json!(19)),
            ("tokens_predicted", Value::Null),
            ("content", json!("   ")),
            ("tokens_predicted", json!(0)),
        ] {
            let mut bad = valid.clone();
            bad[field] = value;
            assert!(decode(&bad, 20, 10, "fixture-binding").is_err(), "{field}");
        }
    }
    #[tokio::test]
    async fn owned_runtime_unloads_after_sixty_seconds_without_work() {
        tokio::time::pause();
        let adapter = LocalAdapter::owned(process::idle_fixture(), fixture_config());
        tokio::time::advance(Duration::from_secs(59)).await;
        assert!(adapter.process.pid().is_ok());
        tokio::time::advance(Duration::from_millis(1001)).await;
        tokio::task::yield_now().await;
        assert!(
            adapter.process.pid().is_err(),
            "idle runtime must be stopped"
        );
        tokio::time::resume();
        adapter.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn idle_expiry_waits_for_owned_work_and_restarts_the_idle_window() {
        tokio::time::pause();
        let adapter = LocalAdapter::owned(process::idle_fixture(), fixture_config());
        let work = ActiveCall {
            process: &adapter.process,
            last_activity: adapter.serial.lock().await,
            finished: true,
        };
        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::task::yield_now().await;
        assert!(
            adapter.process.pid().is_ok(),
            "owned work blocks idle unload"
        );
        drop(work);
        tokio::time::advance(Duration::from_secs(59)).await;
        assert!(
            adapter.process.pid().is_ok(),
            "completion resets the window"
        );
        tokio::time::advance(Duration::from_millis(1001)).await;
        tokio::task::yield_now().await;
        assert!(
            adapter.process.pid().is_err(),
            "unload after the new idle window"
        );
        tokio::time::resume();
        adapter.shutdown().await.unwrap();
    }

    /// A runtime that takes a request and never answers it.
    async fn stalled_adapter(job_timeout_seconds: u64) -> (Arc<LocalAdapter>, std::path::PathBuf) {
        let (process, allow_listen, listening, marker) = process::stalled_fixture();
        let config = RuntimeConfig {
            ownership_directory: "/unused".into(),
            model_id: "fixture".into(),
            runtime_files: vec![],
            executable: "llama-server".into(),
            model: process::Artifact {
                path: "/unused".into(),
                sha256: "0".repeat(64),
            },
            model_shards: vec![],
            context_tokens: 8192,
            output_tokens: 512,
            threads: 1,
            load_timeout_seconds: 1,
            call_timeout_seconds: 30,
            job_timeout_seconds,
        };
        let adapter = LocalAdapter::owned(process, config);
        // Allow for sandbox and interpreter startup under parallel CI load.
        let startup_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while !adapter.process.socket.exists() {
            adapter
                .process
                .pid()
                .expect("owned fixture exited before readiness");
            assert!(
                tokio::time::Instant::now() < startup_deadline,
                "owned fixture did not start"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The fixture waits here so the bound-but-not-listening state is
        // exercised even if the test runner is delayed.
        assert!(!listening.exists());
        std::fs::write(allow_listen, b"").unwrap();
        while !listening.exists() {
            adapter
                .process
                .pid()
                .expect("owned fixture exited before listening");
            assert!(
                tokio::time::Instant::now() < startup_deadline,
                "owned fixture did not listen"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        (adapter, marker)
    }

    #[tokio::test]
    async fn cancelled_generation_stops_its_owned_runtime_and_cannot_be_reused() {
        let (adapter, marker) = stalled_adapter(60).await;
        let request = LlmRequest {
            model: "fixture".into(),
            system: "synthetic".into(),
            document: None,
            user_notes: None,
            instruction: "synthetic".into(),
            citations: false,
            output_format: None,
            effort: None,
            max_output_tokens: 128,
        };
        let copy = adapter.clone();
        let req = request.clone();
        let call = tokio::spawn(async move { copy.complete(&req).await });
        let dispatch_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !marker.exists() {
            assert!(
                !call.is_finished(),
                "request ended before reaching the fixture"
            );
            assert!(
                tokio::time::Instant::now() < dispatch_deadline,
                "request did not reach the ready fixture"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        call.abort();
        let _ = tokio::time::timeout(Duration::from_secs(1), call)
            .await
            .expect("cancellation must complete within its own one-second budget");
        assert!(adapter.process.pid().is_err());
        let next = tokio::time::timeout(Duration::from_millis(250), adapter.complete(&request))
            .await
            .unwrap();
        assert!(next.unwrap_err().to_string().contains("stopped"));
        adapter.shutdown().await.unwrap();
    }
}
