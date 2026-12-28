//! Runs the summary pipeline over the #236 corpus with one local model and
//! writes what it produced, one JSON line per generation. It scores nothing:
//! `tools/summary-eval/observe.py` does that, from this file.
//!
//! Owned artifacts and synthetic transcripts only. No library, microphone,
//! keychain, hosted engine or download.
#[cfg(target_os = "macos")]
fn main() -> Result<(), String> {
    if let Some(result) = fotwd::local_summary::run_worker_if_requested() {
        return result;
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|_| "evaluation runtime unavailable")?
        .block_on(eval::run())
}

#[cfg(target_os = "macos")]
mod eval {
    use fotw_stt::{Source, TranscriptSegment};
    use fotw_summarize::{
        document::TranscriptDocument,
        pipeline::{Pipeline, PipelineConfig, Warning},
        template::{FALLBACK_SLUG, TemplateSet},
    };
    use fotwd::local_summary::{LocalAdapter, RuntimeConfig};
    use serde_json::{Value, json};
    use std::{io::Write as _, sync::Arc, time::Instant};

    #[derive(serde::Deserialize)]
    struct Fixture {
        id: String,
        segments: Vec<String>,
        #[serde(default)]
        speakers: Vec<String>,
    }

    const USAGE: &str =
        "usage: local_summary_eval CONFIG.json FIXTURES.json OUT.jsonl FIRST_RUN LAST_RUN";

    fn document(fixture: &Fixture) -> TranscriptDocument {
        let segments: Vec<_> = fixture
            .segments
            .iter()
            .enumerate()
            .map(|(index, text)| {
                let mut segment =
                    TranscriptSegment::new("evaluation", Source::System, "fixture", "fixture");
                // The document sorts by time, so indices stay the corpus's.
                segment.start_ms = index as u64 * 5_000;
                segment.end_ms = segment.start_ms + 4_000;
                segment.speaker = fixture.speakers.get(index).cloned();
                segment.text.clone_from(text);
                segment.is_final = true;
                segment
            })
            .collect();
        TranscriptDocument::from_segments(&segments)
    }

    /// One whole summary, as the app makes it. The extraction may be asked for
    /// once more, which is the retry the contract allows.
    async fn generate(adapter: &LocalAdapter, document: &TranscriptDocument) -> Value {
        let templates = TemplateSet::builtin();
        let template = templates.get(FALLBACK_SLUG).expect("built in");
        let mut attempts = Vec::new();
        loop {
            let run = Pipeline::new(adapter, adapter)
                .with_config(PipelineConfig {
                    template_body: template.prompt_body(),
                    ..PipelineConfig::default()
                })
                .run(document, "")
                .await;
            let outcome = match run {
                Ok(outcome) => outcome,
                Err(error) => {
                    attempts.push(false);
                    return json!({"attempts": attempts, "error": error.to_string()});
                }
            };
            let valid = !outcome
                .warnings
                .iter()
                .any(|w| matches!(w, Warning::ExtractionFailed { .. }));
            attempts.push(valid);
            if !valid && attempts.len() < 2 {
                continue;
            }
            return json!({
                "attempts": attempts,
                "blocks": outcome.blocks,
                "extraction": outcome.validation.extraction,
                "dropped": outcome.validation.drop_count(),
                "adjusted": outcome.validation.adjusted.len(),
                "map_reduced": outcome.map_reduced,
                "input_tokens": outcome.usage_a.input_tokens + outcome.usage_b.input_tokens,
                "output_tokens": outcome.usage_a.output_tokens + outcome.usage_b.output_tokens,
            });
        }
    }

    pub async fn run() -> Result<(), String> {
        let args: Vec<_> = std::env::args().skip(1).collect();
        let [config, fixtures, out, first, last] = args.as_slice() else {
            return Err(USAGE.into());
        };
        let read = |path: &str| std::fs::read(path).map_err(|e| format!("{path}: {e}"));
        let config: RuntimeConfig =
            serde_json::from_slice(&read(config)?).map_err(|e| format!("configuration: {e}"))?;
        let fixtures: Vec<Fixture> =
            serde_json::from_slice(&read(fixtures)?).map_err(|e| format!("fixtures: {e}"))?;
        let (first, last): (u32, u32) = (
            first.parse().map_err(|_| USAGE)?,
            last.parse().map_err(|_| USAGE)?,
        );
        let mut out = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(out)
            .map_err(|e| e.to_string())?;
        let mut loaded: Option<Arc<LocalAdapter>> = None;
        for run in first..=last {
            for fixture in &fixtures {
                let document = document(fixture);
                let started = Instant::now();
                let mut load_ms = None;
                let mut record = if document.is_empty() {
                    // The app refuses a meeting without speech before it
                    // starts a model, so there is no generation to judge.
                    json!({"attempts": [true], "refused_empty": true})
                } else {
                    let adapter = match &loaded {
                        Some(adapter) => Arc::clone(adapter),
                        None => {
                            let adapter = LocalAdapter::launch(config.clone()).await?;
                            load_ms = Some(started.elapsed().as_millis() as u64);
                            loaded = Some(Arc::clone(&adapter));
                            adapter
                        }
                    };
                    let limit = std::time::Duration::from_secs(config.job_timeout_seconds);
                    tokio::time::timeout(limit, generate(&adapter, &document))
                        .await
                        .unwrap_or_else(
                            |_| json!({"attempts": [false], "error": "job deadline exceeded"}),
                        )
                };
                if record.get("error").is_some()
                    && let Some(adapter) = loaded.take()
                {
                    // A failed call can end the process. Start the next clean.
                    let _ = adapter.shutdown().await;
                }
                record["id"] = json!(fixture.id);
                record["run"] = json!(run);
                record["elapsed_ms"] = json!(started.elapsed().as_millis() as u64);
                record["load_ms"] = json!(load_ms);
                writeln!(out, "{record}").map_err(|e| e.to_string())?;
                eprintln!(
                    "run {run} {} {} ms{}",
                    fixture.id,
                    record["elapsed_ms"],
                    record["error"]
                        .as_str()
                        .map_or(String::new(), |e| format!(" FAILED: {e}"))
                );
            }
        }
        if let Some(adapter) = loaded {
            adapter.shutdown().await?;
        }
        Ok(())
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("local summary runtime requires supported macOS");
}
