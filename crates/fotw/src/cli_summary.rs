use std::path::Path;

use fotw_stt::TranscriptSegment;
use fotw_summarize::document::TranscriptDocument;

pub fn render(
    segments: &[TranscriptSegment],
    config: Option<&Path>,
    mock: bool,
) -> Result<String, String> {
    let document = TranscriptDocument::from_segments(segments);
    if document.is_empty() {
        return Ok("# Summary\n\nNo speech was transcribed.\n".into());
    }
    if let Some(config) = config {
        return local(&document, config);
    }
    if mock {
        return fotw_summarize::testing::block_on(run(
            &document,
            &FixtureProse,
            &FixtureExtraction,
        ));
    }

    // A credential-free summary is available even on a machine with no LLM.
    // Take short, evenly spaced excerpts so long meetings include the ending.
    let mut summary = String::from("# Summary\n\nRecovered transcript excerpts\n\n");
    let count = document.len().min(8);
    for i in 0..count {
        let index = i * (document.len() - 1) / (count - 1).max(1);
        let segment = &document.segments()[index];
        let seconds = segment.start_ms / 1000;
        let text = segment
            .text
            .split_whitespace()
            .take(24)
            .collect::<Vec<_>>()
            .join(" ");
        summary.push_str(&format!(
            "- [{:02}:{:02}] {text}\n",
            seconds / 60,
            seconds % 60
        ));
    }
    Ok(summary)
}

async fn run(
    document: &TranscriptDocument,
    prose: &dyn fotw_summarize::LlmAdapter,
    extraction: &dyn fotw_summarize::LlmAdapter,
) -> Result<String, String> {
    fotw_summarize::pipeline::Pipeline::new(prose, extraction)
        .run(document, "")
        .await
        .map(|summary| summary.markdown())
        .map_err(|error| error.to_string())
}

#[cfg(target_os = "macos")]
fn local(document: &TranscriptDocument, config: &Path) -> Result<String, String> {
    use fotwd::local_summary::LocalAdapter;
    let file = std::fs::File::open(config).map_err(|error| error.to_string())?;
    let config = serde_json::from_reader(file).map_err(|error| error.to_string())?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?
        .block_on(async {
            let adapter = LocalAdapter::launch(config).await?;
            let result = run(document, adapter.as_ref(), adapter.as_ref()).await;
            let stopped = adapter.shutdown().await;
            result.and_then(|summary| stopped.map(|()| summary))
        })
}

#[cfg(not(target_os = "macos"))]
fn local(_: &TranscriptDocument, _: &Path) -> Result<String, String> {
    Err("the local summary runtime is unavailable on this platform".into())
}

use fotw_summarize::adapter::{AnnotatedBlock, LlmAdapter, LlmRequest, LlmResponse};
use fotw_summarize::capabilities::Capabilities;
use fotw_summarize::error::SummarizeError;
use fotw_summarize::transport::BoxFuture;

struct FixtureProse;
struct FixtureExtraction;

impl LlmAdapter for FixtureProse {
    fn capabilities(&self) -> Capabilities {
        Capabilities::local_default()
    }

    fn model_id(&self) -> &str {
        "fixture-prose"
    }

    fn complete<'a>(
        &'a self,
        _: &'a LlmRequest,
    ) -> BoxFuture<'a, Result<LlmResponse, SummarizeError>> {
        fixture_response("# Mock summary\n\nFixture audio reached the summary pipeline.\n")
    }
}

impl LlmAdapter for FixtureExtraction {
    fn capabilities(&self) -> Capabilities {
        Capabilities::local_default()
    }

    fn model_id(&self) -> &str {
        "fixture-extraction"
    }

    fn complete<'a>(
        &'a self,
        _: &'a LlmRequest,
    ) -> BoxFuture<'a, Result<LlmResponse, SummarizeError>> {
        fixture_response(
            r#"{"action_items":[],"decisions":[],"open_questions":[],"follow_ups":[],"topics":[]}"#,
        )
    }
}

fn fixture_response(text: &'static str) -> BoxFuture<'static, Result<LlmResponse, SummarizeError>> {
    Box::pin(async move {
        Ok(LlmResponse {
            blocks: vec![AnnotatedBlock {
                text: text.into(),
                citations: Vec::new(),
            }],
            stop_reason: None,
            usage: Default::default(),
        })
    })
}
