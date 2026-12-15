//! Dictation-specific transport: reuse the recorder's wire contract and normalizer,
//! but require end-of-stream metadata before committing, rather than a timed sleep.
use crate::transcript::Transcript;
use fotw_stt::{
    DeepgramEndpoint, DeepgramStreamParams, Source, SttError, SttErrorClass,
    deepgram::{DeepgramConfig, DeepgramNormalizer, DeepgramResult},
};
use futures_util::{SinkExt, StreamExt};
use std::{collections::HashSet, time::Duration};
use tokio::sync::mpsc;
use tokio_tungstenite::{
    WebSocketStream, connect_async,
    tungstenite::{
        Error as WebSocketError, Message,
        client::IntoClientRequest,
        http::{HeaderValue, header::AUTHORIZATION},
    },
};
pub async fn transcribe(
    key: String,
    audio: mpsc::Receiver<Vec<i16>>,
    endpoint: DeepgramEndpoint,
    deadline: Duration,
) -> Result<String, String> {
    transcribe_typed(key, audio, endpoint, deadline, deadline)
        .await
        .map_err(|e| e.message)
}

fn failure(class: SttErrorClass, message: &str) -> SttError {
    SttError::new(class, "deepgram", message)
}

// Provider messages can echo request or transcript data. Keep the class and retry policy.
fn safe_provider_error(mut error: SttError) -> SttError {
    error.message = error.class.user_hint().into();
    error.detail = None;
    error
}

/// Typed failures let fallback distinguish outages from invalid requests.
pub async fn transcribe_typed(
    key: String,
    audio: mpsc::Receiver<Vec<i16>>,
    endpoint: DeepgramEndpoint,
    connect_deadline: Duration,
    final_deadline: Duration,
) -> Result<String, SttError> {
    transcribe_with_vocabulary(key, audio, endpoint, connect_deadline, final_deadline, &[]).await
}

/// Send validated recognition hints only; snippets never enter provider prompts.
pub async fn transcribe_with_vocabulary(
    key: String,
    audio: mpsc::Receiver<Vec<i16>>,
    endpoint: DeepgramEndpoint,
    connect_deadline: Duration,
    final_deadline: Duration,
    hints: &[String],
) -> Result<String, SttError> {
    let profile = crate::vocabulary::Profile {
        recognition_hints: hints.to_vec(),
        ..Default::default()
    };
    transcribe_with_profile(
        key,
        audio,
        endpoint,
        connect_deadline,
        final_deadline,
        &profile,
    )
    .await
}

pub async fn transcribe_with_profile(
    key: String,
    audio: mpsc::Receiver<Vec<i16>>,
    endpoint: DeepgramEndpoint,
    connect_deadline: Duration,
    final_deadline: Duration,
    profile: &crate::vocabulary::Profile,
) -> Result<String, SttError> {
    transcribe_with_start(
        key,
        audio,
        endpoint,
        connect_deadline,
        final_deadline,
        profile,
        || {},
    )
    .await
}

pub(crate) async fn transcribe_with_start(
    key: String,
    audio: mpsc::Receiver<Vec<i16>>,
    endpoint: DeepgramEndpoint,
    connect_deadline: Duration,
    final_deadline: Duration,
    profile: &crate::vocabulary::Profile,
    connected: impl FnOnce(),
) -> Result<String, SttError> {
    profile
        .validate()
        .map_err(|e| failure(SttErrorClass::BadRequest, &e))?;
    crate::language::validate_deepgram(&profile.language)
        .map_err(|e| failure(SttErrorClass::BadRequest, &e))?;
    if !endpoint.is_secure() && endpoint.host != "127.0.0.1" {
        return Err(failure(
            SttErrorClass::BadRequest,
            "Unencrypted remote provider rejected",
        ));
    }
    let hints = match profile.hints_for(fotw_stt::SttCapabilities::deepgram().custom_vocabulary) {
        fotw_stt::vocabulary::HintSelection::NotRequested => &[][..],
        fotw_stt::vocabulary::HintSelection::Supported {
            mechanism: fotw_stt::CustomVocabulary::Keyterm,
            terms,
        } => terms,
        _ => {
            return Err(failure(
                SttErrorClass::BadRequest,
                "Selected speech adapter cannot encode these recognition hints",
            ));
        }
    };
    let params = DeepgramStreamParams::spec()
        .with_diarize(false)
        .with_keyterms(hints.iter().cloned())
        .with_language(&profile.language);
    let mut request = endpoint
        .url_with(&params.to_query())
        .into_client_request()
        .map_err(|_| failure(SttErrorClass::BadRequest, "Invalid provider configuration"))?;
    request.headers_mut().insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Token {key}"))
            .map_err(|_| failure(SttErrorClass::Auth, "Invalid API key format"))?,
    );
    let (socket, _) = tokio::time::timeout(connect_deadline, connect_async(request))
        .await
        .map_err(|_| failure(SttErrorClass::Network, "Provider connection timed out"))?
        .map_err(|e| safe_provider_error(fotw_stt::map_transport_error(&e)))?;
    connected();
    transcribe_socket(socket, audio, final_deadline).await
}

async fn transcribe_socket(
    mut socket: WebSocketStream<impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>,
    mut audio: mpsc::Receiver<Vec<i16>>,
    final_deadline: Duration,
) -> Result<String, SttError> {
    let mut dictation = DictationResults {
        normalizer: DeepgramNormalizer::new(DeepgramConfig::new("dictation", Source::Mic)),
        transcript: Transcript::default(),
        seen_chunks: HashSet::new(),
    };
    let mut keepalive = tokio::time::interval(Duration::from_secs(4));
    keepalive.tick().await;
    loop {
        tokio::select! {
            chunk = audio.recv() => {
                let Some(pcm) = chunk else { break };
                socket.send(Message::binary(fotw_stt::to_linear16_le(&pcm))).await
                    .map_err(|_| failure(SttErrorClass::Network, "Audio connection lost"))?;
            }
            message = socket.next() => {
                dictation.receive(message)?;
            }
            _ = keepalive.tick() => {
                socket.send(Message::text(fotw_stt::deepgram_wire::KEEPALIVE_FRAME)).await
                    .map_err(|_| failure(SttErrorClass::Network, "Provider disconnected"))?;
            }
        }
    }

    // Bound the CloseStream write and the entire drain with one deadline.
    tokio::time::timeout(final_deadline, async {
        socket
            .send(Message::text(fotw_stt::deepgram_wire::CLOSE_STREAM_FRAME))
            .await
            .map_err(|_| failure(SttErrorClass::Network, "Cannot finalize transcription"))?;
        while !dictation.receive(socket.next().await)? {}
        Ok(dictation.finish())
    })
    .await
    .map_err(|_| {
        failure(
            SttErrorClass::Network,
            "Finalization timed out; no text inserted",
        )
    })?
}

struct DictationResults {
    normalizer: DeepgramNormalizer,
    transcript: Transcript,
    seen_chunks: HashSet<(u64, u64, bool, String)>,
}

impl DictationResults {
    /// Returns true for the provider's completion metadata.
    fn receive(
        &mut self,
        message: Option<Result<Message, WebSocketError>>,
    ) -> Result<bool, SttError> {
        let raw = match message {
            Some(Ok(Message::Text(raw))) => raw,
            Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                return Err(failure(
                    SttErrorClass::Network,
                    "Provider disconnected before finalization; no text inserted",
                ));
            }
            // Tungstenite queues Pong replies and flushes them on subsequent reads or writes.
            _ => return Ok(false),
        };
        let wire: serde_json::Value = serde_json::from_str(raw.as_str())
            .map_err(|_| failure(SttErrorClass::BadRequest, "Invalid provider response"))?;
        match wire["type"].as_str() {
            Some("Error") => {
                let error: fotw_stt::deepgram_wire::DeepgramErrorFrame =
                    serde_json::from_value(wire).map_err(|_| {
                        failure(SttErrorClass::BadRequest, "Invalid provider error")
                    })?;
                Err(safe_provider_error(error.to_stt_error()))
            }
            Some("Metadata") => Ok(true),
            Some("Results") | None if wire["is_final"] == true => {
                let result: DeepgramResult = serde_json::from_value(wire).map_err(|_| {
                    failure(SttErrorClass::BadRequest, "Invalid transcript response")
                })?;
                // The normalizer mints utterance IDs, so suppress replays before it
                // appends the chunk. Timings distinguish intentional repeated words.
                if let (Some(start), Some(duration), Some(alternative)) =
                    (result.start, result.duration, result.primary_alternative())
                    && duration > 0.0
                    && !self.seen_chunks.insert((
                        start.to_bits(),
                        duration.to_bits(),
                        result.speech_final,
                        alternative.transcript.clone(),
                    ))
                {
                    return Ok(false);
                }
                if let Some(segment) = self.normalizer.push_message(&result)
                    && segment.is_final
                {
                    self.transcript
                        .accept(&segment.id, segment.revision, &segment.text, true);
                }
                Ok(false)
            }
            _ => Ok(false),
        }
    }

    fn finish(mut self) -> String {
        if let Some(segment) = self.normalizer.finish() {
            self.transcript
                .accept(&segment.id, segment.revision, &segment.text, true);
        }
        self.transcript.text()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};

    #[tokio::test]
    async fn close_stream_drains_replayed_and_trailing_finals_once() {
        let (client, provider) = tokio::io::duplex(4096);
        let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let mut provider = WebSocketStream::from_raw_socket(provider, Role::Server, None).await;
        let (tx, rx) = mpsc::channel(1);
        drop(tx);

        let script = async {
            assert_eq!(
                provider.next().await.unwrap().unwrap(),
                Message::text(fotw_stt::deepgram_wire::CLOSE_STREAM_FRAME)
            );
            for start in [0.0, 0.0, 0.01] {
                let result = serde_json::json!({
                    "type": "Results", "start": start, "duration": 0.01,
                    "is_final": true, "channel": {"alternatives": [{"transcript": "Again."}]}
                });
                provider
                    .send(Message::text(result.to_string()))
                    .await
                    .unwrap();
            }
            provider
                .send(Message::text(r#"{"type":"Metadata"}"#))
                .await
                .unwrap();
        };
        let (result, ()) = tokio::join!(
            transcribe_socket(client, rx, Duration::from_secs(1)),
            script
        );
        assert_eq!(result.unwrap(), "Again. Again.");
    }

    #[tokio::test]
    async fn finalization_deadline_covers_a_blocked_close_stream_write() {
        let (client, _unread_provider) = tokio::io::duplex(1);
        let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let (tx, rx) = mpsc::channel(1);
        drop(tx);

        let result = tokio::time::timeout(
            Duration::from_millis(250),
            transcribe_socket(client, rx, Duration::from_millis(20)),
        )
        .await;
        let error = result
            .expect("CloseStream write exceeded its deadline")
            .unwrap_err();
        assert!(error.message.contains("Finalization timed out"));
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[test]
    fn provider_error_text_is_withheld_from_dictation_status() {
        let error = fotw_stt::deepgram_wire::map_http_status(
            503,
            Some("2"),
            "synthetic private text echoed by the provider",
        );
        let error = safe_provider_error(error);
        assert_eq!(error.class, SttErrorClass::Server);
        assert_eq!(error.retry_after_ms, Some(2000));
        assert!(!format!("{error:?}").contains("synthetic private text"));
    }
}
