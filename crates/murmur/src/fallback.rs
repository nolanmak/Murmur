//! Whole-utterance arbitration for explicitly selected cloud-to-local dictation.
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::{sync::mpsc, time::Instant};

/// Per-attempt progress; each capture owns a fresh instance so late updates
/// cannot overwrite a later dictation's UI.
#[derive(Clone, Default)]
pub struct Progress(Arc<AtomicU64>, Live);

/// A streaming engine's running text for one attempt (nolanmak/murmur-deprecated#100): display only,
/// never inserted. Once the attempt's stream is over it takes no more text.
#[derive(Clone, Default)]
struct Live(Arc<std::sync::Mutex<(Option<String>, bool)>>);

/// Ends the attempt's live text when dropped.
pub struct LiveGuard(Live);
impl Drop for LiveGuard {
    fn drop(&mut self) {
        self.0.0.lock().unwrap_or_else(|e| e.into_inner()).1 = true;
    }
}

fn engine_bit(engine: crate::speech::LocalEngine) -> u64 {
    u64::from(engine == crate::speech::LocalEngine::Parakeet)
}
fn engine_of(packed: u64) -> crate::speech::LocalEngine {
    if packed >> 8 & 1 == 1 {
        crate::speech::LocalEngine::Parakeet
    } else {
        crate::speech::LocalEngine::Whisper
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stage {
    #[default]
    Preparing,
    CheckingLocal(crate::speech::LocalEngine),
    Cloud,
    Retrying,
    /// A local engine, whose text gets this many vocabulary correction
    /// targets (nolanmak/murmur-deprecated#102).
    Local {
        engine: crate::speech::LocalEngine,
        corrections: u32,
    },
    /// Local streaming dictation (nolanmak/murmur-deprecated#100), whose final gets this many
    /// vocabulary correction targets.
    Streaming {
        corrections: u32,
    },
    /// The stream failed mid-utterance; its audio went to this batch engine.
    StreamingRetried {
        engine: crate::speech::LocalEngine,
    },
    /// Streaming was not ready before recording; this batch engine took it.
    StreamingUnavailable {
        engine: crate::speech::LocalEngine,
    },
}
impl Progress {
    pub fn stage(&self) -> Stage {
        let packed = self.0.load(std::sync::atomic::Ordering::Acquire);
        match packed & 0xff {
            1 => Stage::Cloud,
            2 => Stage::Retrying,
            3 => Stage::Local {
                engine: engine_of(packed),
                corrections: (packed >> 16) as u32,
            },
            4 => Stage::Streaming {
                corrections: (packed >> 16) as u32,
            },
            5 => Stage::StreamingRetried {
                engine: engine_of(packed),
            },
            6 => Stage::StreamingUnavailable {
                engine: engine_of(packed),
            },
            7 => Stage::CheckingLocal(engine_of(packed)),
            _ => Stage::Preparing,
        }
    }
    /// The streaming engine's latest partial text, while the attempt runs.
    pub fn live(&self) -> Option<String> {
        self.1.0.lock().unwrap_or_else(|e| e.into_inner()).0.clone()
    }
    pub(crate) fn set_live(&self, text: &str) {
        let mut live = self.1.0.lock().unwrap_or_else(|e| e.into_inner());
        if !live.1 {
            live.0 = Some(text.to_owned());
        }
    }
    /// The stream died: take its last partial off screen now, while the key
    /// may still be held, and take no more.
    pub(crate) fn end_live(&self) {
        *self.1.0.lock().unwrap_or_else(|e| e.into_inner()) = (None, true);
    }
    /// Hold while a stream runs; dropping it ends the live text for good.
    pub(crate) fn live_guard(&self) -> LiveGuard {
        LiveGuard(self.1.clone())
    }
    pub(crate) fn set(&self, stage: Stage) {
        let packed = match stage {
            Stage::Preparing => 0,
            Stage::CheckingLocal(engine) => 7 | engine_bit(engine) << 8,
            Stage::Cloud => 1,
            Stage::Retrying => 2,
            Stage::Local {
                engine,
                corrections,
            } => 3 | engine_bit(engine) << 8 | u64::from(corrections) << 16,
            Stage::Streaming { corrections } => 4 | u64::from(corrections) << 16,
            Stage::StreamingRetried { engine } => 5 | engine_bit(engine) << 8,
            Stage::StreamingUnavailable { engine } => 6 | engine_bit(engine) << 8,
        };
        self.0.store(packed, std::sync::atomic::Ordering::Release);
    }
}
impl Stage {
    /// Show the winning provider even when it completes between UI polls.
    pub fn completion_message(self, message: &str) -> String {
        if let Self::Cloud
        | Self::Local { .. }
        | Self::Streaming { corrections: 1.. }
        | Self::StreamingRetried { .. }
        | Self::StreamingUnavailable { .. } = self
        {
            format!("{message} · {}", self.label())
        } else {
            message.to_owned()
        }
    }
    pub fn label(self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::Preparing => "Checking speech engine".into(),
            Self::CheckingLocal(engine) => format!("Checking {} readiness", engine.label()).into(),
            Self::Cloud => "Deepgram".into(),
            Self::Retrying => "Retrying Deepgram".into(),
            Self::Local {
                engine,
                corrections: 0,
            } => engine.label().into(),
            Self::Local {
                engine,
                corrections,
            } => format!(
                "{}: {corrections} vocabulary correction{} available",
                engine.label(),
                if corrections == 1 { "" } else { "s" }
            )
            .into(),
            Self::Streaming { corrections: 0 } => "Local streaming".into(),
            Self::Streaming { corrections } => format!(
                "Local streaming: {corrections} vocabulary correction{} available",
                if corrections == 1 { "" } else { "s" }
            )
            .into(),
            Self::StreamingRetried { engine } => {
                format!("Streaming failed; retried on {}", engine.label()).into()
            }
            Self::StreamingUnavailable { engine } => {
                format!("Streaming not ready; used {}", engine.label()).into()
            }
        }
    }
}

#[derive(Clone, Copy)]
pub struct Deadlines {
    pub connect: Duration,
    pub cloud_final: Duration,
    pub local: Duration,
}
impl Default for Deadlines {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(2),
            cloud_final: Duration::from_secs(3),
            local: Duration::from_secs(180),
        }
    }
}
pub async fn transcribe(
    key: String,
    audio: mpsc::Receiver<Vec<i16>>,
    cloud: fotw_stt::DeepgramEndpoint,
    local: impl Into<crate::local_stt::LocalTranscriber>,
    control: Arc<AtomicU8>,
    deadlines: Deadlines,
) -> Result<String, String> {
    transcribe_observed(
        key,
        audio,
        cloud,
        local,
        control,
        deadlines,
        Progress::default(),
    )
    .await
}

pub async fn transcribe_observed(
    key: String,
    audio: mpsc::Receiver<Vec<i16>>,
    cloud: fotw_stt::DeepgramEndpoint,
    local: impl Into<crate::local_stt::LocalTranscriber>,
    control: Arc<AtomicU8>,
    deadlines: Deadlines,
    progress: Progress,
) -> Result<String, String> {
    transcribe_with_vocabulary(key, audio, cloud, local, control, deadlines, progress, &[]).await
}

#[allow(
    clippy::too_many_arguments,
    reason = "preserve the injected transport/deadline seam while sharing immutable utterance hints"
)]
pub async fn transcribe_with_vocabulary(
    key: String,
    audio: mpsc::Receiver<Vec<i16>>,
    cloud: fotw_stt::DeepgramEndpoint,
    local: impl Into<crate::local_stt::LocalTranscriber>,
    control: Arc<AtomicU8>,
    deadlines: Deadlines,
    progress: Progress,
    hints: &[String],
) -> Result<String, String> {
    let profile = crate::vocabulary::Profile {
        recognition_hints: hints.to_vec(),
        ..Default::default()
    };
    transcribe_with_profile(
        key, audio, cloud, local, control, deadlines, progress, &profile,
    )
    .await
}

#[allow(
    clippy::too_many_arguments,
    reason = "attempt-owned transport and immutable recognition profile"
)]
pub async fn transcribe_with_profile(
    key: String,
    audio: mpsc::Receiver<Vec<i16>>,
    cloud: fotw_stt::DeepgramEndpoint,
    local: impl Into<crate::local_stt::LocalTranscriber>,
    control: Arc<AtomicU8>,
    deadlines: Deadlines,
    progress: Progress,
    profile: &crate::vocabulary::Profile,
) -> Result<String, String> {
    transcribe_released(
        key,
        audio,
        cloud,
        local.into(),
        control,
        deadlines,
        progress,
        profile,
        &OnceLock::new(),
    )
    .await
}

#[allow(
    clippy::too_many_arguments,
    reason = "attempt-owned transport and capture release clock"
)]
pub(crate) async fn transcribe_released(
    key: String,
    mut audio: mpsc::Receiver<Vec<i16>>,
    cloud: fotw_stt::DeepgramEndpoint,
    local: crate::local_stt::LocalTranscriber,
    control: Arc<AtomicU8>,
    deadlines: Deadlines,
    progress: Progress,
    profile: &crate::vocabulary::Profile,
    released: &OnceLock<Instant>,
) -> Result<String, String> {
    profile.validate()?;
    crate::language::validate_deepgram(&profile.language)?;
    if local.language() != profile.language {
        return Err("Local language preflight does not match this utterance".into());
    }
    let corrections = crate::vocabulary::VocabularyMatcher::new(profile);
    let start_cloud = |rx, connect, connected: Arc<AtomicBool>| {
        crate::streaming::transcribe_with_start(
            key.clone(),
            rx,
            cloud.clone(),
            connect,
            deadlines.cloud_final,
            profile,
            move || connected.store(true, Ordering::Relaxed),
        )
    };
    match arbitrate(
        &mut audio,
        &control,
        deadlines,
        &progress,
        released,
        local_vocabulary_stage(&local, &corrections),
        start_cloud,
    )
    .await?
    {
        Winner::Cloud(text) => Ok(text),
        Winner::Local(pcm) => local
            .transcribe(&pcm, control, deadlines.local)
            .await
            .map(|text| corrections.apply(&text))
            .map_err(|e| format!("Cloud transcription unavailable; local fallback: {e}")),
    }
}

enum Winner {
    Cloud(String),
    Local(Vec<i16>),
}

async fn arbitrate<F>(
    audio: &mut mpsc::Receiver<Vec<i16>>,
    control: &AtomicU8,
    deadlines: Deadlines,
    progress: &Progress,
    released: &OnceLock<Instant>,
    local_stage: Stage,
    mut start_cloud: impl FnMut(mpsc::Receiver<Vec<i16>>, Duration, Arc<AtomicBool>) -> F,
) -> Result<Winner, String>
where
    F: std::future::Future<Output = Result<String, fotw_stt::SttError>>,
{
    use tokio::time::sleep_until;
    progress.set(Stage::Cloud);
    let start_by = Instant::now() + deadlines.connect;
    let connected = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel(1024);
    let mut sender = Some(tx);
    let mut remote = Some(Box::pin(start_cloud(
        rx,
        deadlines.connect,
        connected.clone(),
    )));
    let mut pcm = Vec::new();
    let mut ended_at = None;
    let mut retry_at = None;
    let mut retried = false;
    let mut tick = tokio::time::interval(Duration::from_millis(10));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if control.load(Ordering::Acquire) == 2 {
            return Err("Cancelled".into());
        }
        let final_by = released
            .get()
            .copied()
            .or(ended_at)
            .map(|at| at + deadlines.cloud_final);
        let startup_by = (!connected.load(Ordering::Relaxed)).then_some(start_by);
        let cutoff = final_by.into_iter().chain(startup_by).min();
        let ended = ended_at.is_some();
        if remote.is_none() && retry_at.is_none() {
            progress.set(local_stage);
            if ended {
                break;
            }
        }
        tokio::select! {
            biased;
            _ = tick.tick() => {}
            _ = async { sleep_until(cutoff.expect("guarded cloud cutoff")).await },
                if cutoff.is_some() && (remote.is_some() || retry_at.is_some()) =>
            {
                // The handshake may have succeeded while this timer was armed.
                if !connected.load(Ordering::Relaxed)
                    || final_by.is_some_and(|at| Instant::now() >= at)
                {
                    // Drop the socket before local inference. A late cloud final
                    // has no path to the attempt's single completion.
                    remote = None;
                    sender = None;
                    retry_at = None;
                }
            }
            _ = async { sleep_until(retry_at.expect("guarded retry")).await },
                if retry_at.is_some() =>
            {
                retry_at = None;
                let connect = if connected.load(Ordering::Relaxed) {
                    deadlines.connect
                } else {
                    start_by.saturating_duration_since(Instant::now())
                };
                if !connect.is_zero() {
                    progress.set(Stage::Cloud);
                    let (tx, rx) = mpsc::channel(1024);
                    for chunk in pcm.chunks(16_000) {
                        tx.try_send(chunk.to_vec()).map_err(|_| "Cannot replay bounded dictation")?;
                    }
                    remote = Some(Box::pin(start_cloud(rx, connect, connected.clone())));
                    sender = if ended { None } else { Some(tx) };
                }
            }
            result = async { remote.as_mut().expect("guarded remote").await }, if remote.is_some() => {
                remote = None;
                sender = None;
                if final_by.is_some_and(|at| Instant::now() >= at) {
                    continue;
                }
                let error = match result {
                    Ok(_) if control.load(Ordering::Acquire) == 2 => return Err("Cancelled".into()),
                    Ok(text) if ended => return Ok(Winner::Cloud(text)),
                    Ok(_) => return Err("Provider completed before capture finished; no text inserted".into()),
                    Err(error) if error.failover_policy() == fotw_stt::FailoverPolicy::Surface => {
                        return Err(error.message);
                    }
                    Err(error) => error,
                };
                if error.retryable && !retried {
                    let now = Instant::now();
                    let wait = Duration::from_millis(error.retry_after_ms.unwrap_or(100).max(100));
                    let mut budget = deadlines.connect;
                    if !connected.load(Ordering::Relaxed) {
                        budget = budget.min(start_by.saturating_duration_since(now));
                    }
                    if let Some(final_by) = final_by {
                        budget = budget.min(final_by.saturating_duration_since(now));
                    }
                    // Honor Retry-After in full, if there is time left to retry.
                    if wait < budget {
                        retry_at = Some(now + wait);
                        retried = true;
                        progress.set(Stage::Retrying);
                    }
                }
                // Keep consuming microphone audio after failure, until release.
                // Local inference receives the whole utterance, not an uncertain
                // splice between cloud text and an unaligned audio tail.
            }
            chunk = audio.recv(), if !ended => match chunk {
                Some(mut chunk) => {
                    let retained = crate::capture::append_local_pcm(&mut pcm, &chunk);
                    chunk.truncate(retained);
                    if let Some(tx) = &sender && retained > 0 && tx.try_send(chunk).is_err() {
                        // Slow cloud must not backpressure capture or lose the local
                        // recording. Demote and drain only into the bounded buffer.
                        remote = None;
                        sender = None;
                    }
                }
                None => {
                    sender = None;
                    ended_at = Some(Instant::now());
                }
            }
        }
    }
    Ok(Winner::Local(pcm))
}

/// Local engines receive no recognition hints; their text is corrected from
/// the vocabulary afterwards instead. Cloud text never is: Deepgram already
/// received the hints as keyterms.
pub(crate) fn local_vocabulary_stage(
    endpoint: &crate::local_stt::LocalTranscriber,
    corrections: &crate::vocabulary::VocabularyMatcher,
) -> Stage {
    Stage::Local {
        engine: endpoint.engine(),
        corrections: u32::try_from(corrections.len()).unwrap_or(u32::MAX),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test(start_paused = true)]
    async fn stalled_initial_handshake_demotes_within_one_start_budget() {
        let deadlines = Deadlines::default();
        let (tx, mut audio) = mpsc::channel(2);
        let control = AtomicU8::new(0);
        let progress = Progress::default();
        let local = Stage::Local {
            engine: crate::speech::LocalEngine::Whisper,
            corrections: 0,
        };
        let released = OnceLock::new();
        let attempts = AtomicUsize::new(0);
        let cloud = |rx, connect, _| {
            attempts.fetch_add(1, Ordering::Relaxed);
            async move {
                tokio::time::sleep(connect).await;
                drop(rx);
                Err(fotw_stt::SttError::new(
                    fotw_stt::SttErrorClass::Network,
                    "fixture",
                    "Handshake timed out",
                ))
            }
        };
        let capture = async {
            tx.send(vec![1; 160]).await.unwrap();
            tokio::time::sleep(deadlines.connect + Duration::from_millis(1)).await;
            assert_eq!(progress.stage(), local, "startup budget was exhausted");
            tx.send(vec![2; 160]).await.unwrap();
            drop(tx);
        };
        let (result, ()) = tokio::join!(
            arbitrate(
                &mut audio, &control, deadlines, &progress, &released, local, cloud
            ),
            capture
        );
        let Winner::Local(pcm) = result.unwrap() else {
            panic!("expected a local retry");
        };
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
        assert_eq!(pcm, [[1; 160], [2; 160]].concat());
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_capture_does_not_extend_the_cloud_final_budget() {
        let deadlines = Deadlines::default();
        let (tx, mut audio) = mpsc::channel(2);
        let control = AtomicU8::new(1);
        let progress = Progress::default();
        let local = Stage::Local {
            engine: crate::speech::LocalEngine::Whisper,
            corrections: 0,
        };
        let released = OnceLock::from(Instant::now());
        let cloud = |mut rx: mpsc::Receiver<Vec<i16>>, _, connected: Arc<AtomicBool>| async move {
            connected.store(true, Ordering::Relaxed);
            while rx.recv().await.is_some() {}
            Ok("Late cloud result".into())
        };
        let capture = async {
            tx.send(vec![1; 160]).await.unwrap();
            tokio::time::sleep(deadlines.cloud_final + Duration::from_millis(1)).await;
            assert_eq!(
                progress.stage(),
                local,
                "release budget expired during capture stop"
            );
            tx.send(vec![2; 160]).await.unwrap();
            drop(tx);
        };
        let (result, ()) = tokio::join!(
            arbitrate(
                &mut audio, &control, deadlines, &progress, &released, local, cloud
            ),
            capture
        );
        let Winner::Local(pcm) = result.unwrap() else {
            panic!("expected a local retry");
        };
        assert_eq!(pcm, [[1; 160], [2; 160]].concat());
    }

    #[tokio::test(start_paused = true)]
    async fn cloud_final_at_the_cutoff_loses_to_whole_utterance_fallback() {
        let deadlines = Deadlines::default();
        for offset in [Duration::from_millis(1), Duration::ZERO] {
            let (tx, mut audio) = mpsc::channel(1);
            tx.send(vec![42; 160]).await.unwrap();
            drop(tx);
            let control = AtomicU8::new(1);
            let progress = Progress::default();
            let local = Stage::Local {
                engine: crate::speech::LocalEngine::Whisper,
                corrections: 0,
            };
            let release = Instant::now();
            let released = OnceLock::from(release);
            let cloud = |mut rx: mpsc::Receiver<Vec<i16>>, _, connected: Arc<AtomicBool>| async move {
                connected.store(true, Ordering::Relaxed);
                assert_eq!(rx.recv().await.unwrap(), vec![42; 160]);
                assert!(rx.recv().await.is_none());
                tokio::time::sleep_until(release + deadlines.cloud_final - offset).await;
                Ok("Cloud result".into())
            };
            let result = arbitrate(
                &mut audio, &control, deadlines, &progress, &released, local, cloud,
            )
            .await
            .unwrap();
            if offset.is_zero() {
                let Winner::Local(pcm) = result else {
                    panic!("cloud won at the cutoff");
                };
                assert_eq!(pcm, vec![42; 160]);
            } else {
                let Winner::Cloud(text) = result else {
                    panic!("local ran despite an in-budget cloud final");
                };
                assert_eq!(text, "Cloud result");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retry_policy_honors_short_backoff_and_demotes_auth_quota_and_long_backoff() {
        use fotw_stt::SttErrorClass::{Auth, Quota, RateLimit};

        for (class, wait_ms, retry) in [
            (Auth, 0, false),
            (Quota, 0, false),
            (RateLimit, 60_000, false),
            (RateLimit, 250, true),
        ] {
            let deadlines = Deadlines::default();
            let (tx, mut audio) = mpsc::channel(1);
            tx.send(vec![42; 160]).await.unwrap();
            drop(tx);
            let start = Instant::now();
            let mut attempts = Vec::new();
            let cloud = |mut rx: mpsc::Receiver<Vec<i16>>, _, _| {
                attempts.push(Instant::now() - start);
                let replay = attempts.len() > 1;
                async move {
                    if replay {
                        assert_eq!(rx.recv().await.unwrap(), vec![42; 160]);
                        assert!(rx.recv().await.is_none());
                    }
                    Err(fotw_stt::SttError::from_class(class, "fixture")
                        .with_retry_after_ms(wait_ms))
                }
            };
            let result = arbitrate(
                &mut audio,
                &AtomicU8::new(1),
                deadlines,
                &Progress::default(),
                &OnceLock::new(),
                Stage::Local {
                    engine: crate::speech::LocalEngine::Whisper,
                    corrections: 0,
                },
                cloud,
            )
            .await
            .unwrap();
            let Winner::Local(pcm) = result else {
                panic!("expected a local retry");
            };
            assert_eq!(pcm, vec![42; 160]);
            if retry {
                assert_eq!(attempts.len(), 2);
                assert!(attempts[1] >= Duration::from_millis(wait_ms));
                assert!(attempts[1] < deadlines.connect);
            } else {
                assert_eq!(attempts, [Duration::ZERO], "{class:?}");
                assert_eq!(Instant::now(), start);
            }
        }
    }
}
