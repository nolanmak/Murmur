//! Dictation-specific transport: reuse FlyOnTheWall's wire contract and normalizer,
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
    connect_async,
    tungstenite::{
        Message,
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
    mut audio: mpsc::Receiver<Vec<i16>>,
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
    let (mut socket, _) = tokio::time::timeout(connect_deadline, connect_async(request))
        .await
        .map_err(|_| failure(SttErrorClass::Network, "Provider connection timed out"))?
        .map_err(|e| fotw_stt::map_transport_error(&e))?;
    connected();
    let mut transcript = DictationTranscript::new();
    let mut keepalive = tokio::time::interval(Duration::from_millis(
        fotw_stt::deepgram_wire::DEFAULT_KEEPALIVE_MS,
    ));
    keepalive.tick().await;
    loop {
        tokio::select! {
            chunk = audio.recv() => {
                let Some(pcm) = chunk else { break };
                socket.send(Message::binary(fotw_stt::to_linear16_le(&pcm)))
                    .await
                    .map_err(|_| failure(SttErrorClass::Network, "Audio connection lost"))?;
            }
            frame = socket.next() => {
                transcript.accept_message(frame)?;
            }
            _ = keepalive.tick() => {
                socket.send(Message::text(fotw_stt::deepgram_wire::KEEPALIVE_FRAME))
                    .await
                    .map_err(|_| failure(SttErrorClass::Network, "Provider disconnected"))?;
            }
        }
    }

    // Bound the CloseStream write and the final response with the same deadline.
    tokio::time::timeout(final_deadline, async {
        socket
            .send(Message::text(fotw_stt::deepgram_wire::CLOSE_STREAM_FRAME))
            .await
            .map_err(|_| failure(SttErrorClass::Network, "Cannot finalize transcription"))?;
        while !transcript.accept_message(socket.next().await)? {}
        Ok(transcript.finish())
    })
    .await
    .map_err(|_| {
        failure(
            SttErrorClass::Network,
            "Finalization timed out; no text inserted",
        )
    })?
}

struct DictationTranscript {
    normalizer: DeepgramNormalizer,
    transcript: Transcript,
    final_ranges: HashSet<(u64, u64)>,
}

impl DictationTranscript {
    fn new() -> Self {
        Self {
            normalizer: DeepgramNormalizer::new(DeepgramConfig::new("dictation", Source::Mic)),
            transcript: Transcript::default(),
            final_ranges: HashSet::new(),
        }
    }

    fn accept_message(
        &mut self,
        message: Option<Result<Message, tokio_tungstenite::tungstenite::Error>>,
    ) -> Result<bool, SttError> {
        match message {
            Some(Ok(Message::Text(raw))) => self.accept_frame(raw.as_str()),
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => Err(failure(
                SttErrorClass::Network,
                "Provider disconnected before finalization; no text inserted",
            )),
            // Tungstenite queues Pong automatically and flushes it on the next read or write.
            _ => Ok(false),
        }
    }

    /// Returns whether this frame carries completion metadata.
    fn accept_frame(&mut self, raw: &str) -> Result<bool, SttError> {
        let wire: serde_json::Value = serde_json::from_str(raw)
            .map_err(|_| failure(SttErrorClass::BadRequest, "Invalid provider response"))?;
        if wire["type"] == "Error" {
            let error: fotw_stt::deepgram_wire::DeepgramErrorFrame =
                serde_json::from_value(wire)
                    .map_err(|_| failure(SttErrorClass::BadRequest, "Invalid provider error"))?;
            return Err(error.to_stt_error());
        }
        if wire["type"] == "Metadata" {
            return Ok(true);
        }
        if wire["is_final"] != true {
            return Ok(false);
        }

        let result: DeepgramResult = serde_json::from_value(wire)
            .map_err(|_| failure(SttErrorClass::BadRequest, "Invalid transcript response"))?;
        // A replay would otherwise append the same chunk or mint a new segment ID.
        let range = match (result.start, result.duration) {
            (Some(start), Some(duration)) if start >= 0.0 && duration > 0.0 => {
                Some((start.abs().to_bits(), duration.to_bits()))
            }
            _ => None,
        };
        if range.is_some_and(|range| self.final_ranges.contains(&range)) {
            return Ok(false);
        }
        if let Some(segment) = self.normalizer.push_message(&result) {
            self.final_ranges.extend(range);
            if segment.is_final {
                self.transcript
                    .accept(&segment.id, segment.revision, &segment.text, true);
            }
        }
        Ok(false)
    }

    fn finish(mut self) -> String {
        if let Some(segment) = self.normalizer.finish() {
            self.transcript.accept(
                &segment.id,
                segment.revision,
                &segment.text,
                segment.is_final,
            );
        }
        self.transcript.text()
    }
}

#[cfg(test)]
mod tests {
    use super::DictationTranscript;

    #[test]
    fn replayed_final_chunks_do_not_duplicate_transcript() {
        let mut transcript = DictationTranscript::new();
        let final_frame = |start, speech_final| {
            serde_json::json!({
                "type": "Results",
                "start": start,
                "duration": 0.5,
                "is_final": true,
                "speech_final": speech_final,
                "channel": { "alternatives": [{ "transcript": "Yes." }] }
            })
            .to_string()
        };
        let first = final_frame(0.0, true);
        let second = final_frame(0.5, false);
        for frame in [&first, &second, &first, &second] {
            assert!(!transcript.accept_frame(frame).unwrap());
        }
        assert!(transcript.accept_frame(r#"{"type":"Metadata"}"#).unwrap());
        assert_eq!(transcript.finish(), "Yes. Yes.");
    }
}
