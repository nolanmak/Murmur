//! The Deepgram streaming transport (spec 7.4, STT-03, STT-09).
//!
//! This is the socket the pure normalizer in [`crate::deepgram`] was written to
//! be fed by. It owns the four things a normalizer deliberately does not: the
//! WebSocket, the KeepAlive timer, the 30-second replay ring, and the reconnect
//! loop.
//!
//! Three §7.4 clauses drive most of the design:
//!
//! 1. **KeepAlive is a text frame, every 3–5 s.** Deepgram closes with 1011 /
//!    `NET-0001` after ten seconds with no audio, and a meeting has plenty of
//!    ten-second silences. The keepalive is suppressed while audio is flowing
//!    because audio is itself proof of life.
//! 2. **Audio is binary, control is text.** They are not interchangeable in
//!    either direction: JSON sent as binary is interpreted as PCM.
//! 3. **`diarize_model=v2` is batch-only.** Enforced in
//!    [`DeepgramStreamParams`]
//!    rather than here, so the failure is a config error at build time instead
//!    of a 400 at connect time.
//!
//! Reconnection is STT-09's, and its correctness rests on one invariant:
//! **only a final that closed an utterance normally moves `last_final_end_ms`.**
//!
//! When the socket dies mid-utterance, the partial in flight is finalized so
//! that spec 7.3's "every partial is eventually superseded" still holds. But
//! that synthesized final is not evidence that its audio was transcribed — the
//! provider never got to the end of it — so it must not move the replay anchor.
//! Replay therefore restarts from the last *complete* utterance, the provider
//! re-transcribes the one that was cut off, and the duplicate that produces is
//! removed by comparing normalized leading text against the transcript tail.
//! Letting the synthesized final move the anchor instead would skip the
//! replayed audio, and the words lost would never appear anywhere.
//!
//! Durable handoff uses [`DeepgramStreamConfig::with_confirmed_finals`]. In
//! that mode interrupted partials remain uncommitted, and reconnects do not
//! trim words against synthesized text. The caller must retain pending audio,
//! reset abandoned live partials, and arbitrate provider epochs itself. This
//! option alone neither extends the replay ring nor implements failover.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, RETRY_AFTER};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use crate::backoff::{BackoffPolicy, Jitter, ProcessJitter, ReconnectBudget};
use crate::dedupe::{DEFAULT_TAIL_TOKENS, TranscriptTail, trim_leading_tokens};
use crate::deepgram::{DeepgramConfig, DeepgramNormalizer, PROVIDER};
use crate::deepgram_wire::{
    CLOSE_STREAM_FRAME, DEFAULT_KEEPALIVE_MS, DeepgramEndpoint, DeepgramErrorFrame,
    DeepgramStreamParams, FINALIZE_FRAME, KEEPALIVE_FRAME, map_close, map_http_status,
};
use crate::replay::{PcmRing, to_linear16_le};
use crate::stream::{StreamEvent, StreamState};
use crate::{SttError, SttErrorClass, TranscriptSegment, UlidFactory};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Everything a [`DeepgramStream`] needs to open and keep a connection.
#[derive(Debug, Clone)]
pub struct DeepgramStreamConfig {
    /// Where to connect. Defaults to production; tests point it at a mock.
    pub endpoint: DeepgramEndpoint,
    /// The raw key, sent as `Authorization: Token <key>`.
    pub api_key: String,
    /// The §7.4 query parameters.
    pub params: DeepgramStreamParams,
    /// What the normalizer needs that the wire does not carry.
    pub normalizer: DeepgramConfig,
    /// KeepAlive cadence. §7.4's band is 3–5 s.
    pub keepalive: Duration,
    /// How much audio the replay ring keeps. STT-09 says 30 s.
    pub replay_window_ms: u64,
    /// The reconnect schedule and attempt budget.
    pub backoff: BackoffPolicy,
    /// How much committed transcript to keep for replay deduplication.
    pub tail_tokens: usize,
    /// Where this leg's own audio zero sits on the session clock (#86).
    ///
    /// A session has two capture legs and they do not start together, so a
    /// leg's provider clock — which counts the PCM this socket has swallowed
    /// and nothing else — is not the session clock. This is the constant
    /// between them, applied at connection zero and kept across every
    /// reconnect. Zero for the earlier leg, and zero for a single-leg session,
    /// where there is nothing to line up against.
    pub session_offset_ms: u64,
    /// Emit finals only when the provider confirms them. Durable handoff
    /// controllers must replay interrupted partials instead of committing them.
    /// Off by default to preserve the existing partial-to-final contract.
    pub confirmed_finals_only: bool,
}

impl DeepgramStreamConfig {
    /// A production configuration for one capture stream.
    ///
    /// Diarization on the wire follows the normalizer's setting so the two
    /// cannot disagree — asking Deepgram to diarize while the normalizer is in
    /// forced-`me` mode is paying for labels that are then thrown away.
    #[must_use]
    pub fn new(api_key: impl Into<String>, normalizer: DeepgramConfig) -> Self {
        let params = DeepgramStreamParams::spec().with_diarize(normalizer.diarization_enabled);
        Self {
            endpoint: DeepgramEndpoint::production(),
            api_key: api_key.into(),
            params,
            normalizer,
            keepalive: Duration::from_millis(DEFAULT_KEEPALIVE_MS),
            replay_window_ms: crate::replay::DEFAULT_WINDOW_MS,
            backoff: BackoffPolicy::spec(),
            tail_tokens: DEFAULT_TAIL_TOKENS,
            session_offset_ms: 0,
            confirmed_finals_only: false,
        }
    }

    /// Require provider-confirmed utterance finals for durable replay/handoff.
    ///
    /// Reconnect and shutdown discard dangling partials instead of synthesizing
    /// finals. Callers must retain uncommitted audio and invalidate abandoned
    /// live partials. This does not implement a durable replay store itself.
    #[must_use]
    pub fn with_confirmed_finals(mut self) -> Self {
        self.confirmed_finals_only = true;
        self
    }

    /// Anchor this leg `session_offset_ms` into the session (#86).
    #[must_use]
    pub fn with_session_offset_ms(mut self, session_offset_ms: u64) -> Self {
        self.session_offset_ms = session_offset_ms;
        self
    }

    /// Point this configuration at a local plaintext mock.
    #[must_use]
    pub fn with_endpoint(mut self, endpoint: DeepgramEndpoint) -> Self {
        self.endpoint = endpoint;
        self
    }

    /// Override the KeepAlive cadence.
    #[must_use]
    pub fn with_keepalive(mut self, keepalive: Duration) -> Self {
        self.keepalive = keepalive;
        self
    }

    /// Override the reconnect schedule.
    #[must_use]
    pub fn with_backoff(mut self, backoff: BackoffPolicy) -> Self {
        self.backoff = backoff;
        self
    }

    /// Override the §7.4 query parameters.
    #[must_use]
    pub fn with_params(mut self, params: DeepgramStreamParams) -> Self {
        self.params = params;
        self
    }

    /// Override the replay window.
    #[must_use]
    pub fn with_replay_window_ms(mut self, replay_window_ms: u64) -> Self {
        self.replay_window_ms = replay_window_ms;
        self
    }
}

/// A command from the application to the connection driver.
struct QueuedPcm {
    samples: Vec<i16>,
    pending: Arc<AtomicUsize>,
}

impl Drop for QueuedPcm {
    fn drop(&mut self) {
        self.pending.fetch_sub(self.samples.len(), Ordering::AcqRel);
    }
}

enum Command {
    Audio(QueuedPcm),
    Flush(oneshot::Sender<()>),
    Close(oneshot::Sender<()>),
}

/// A live Deepgram streaming connection.
///
/// The handle is cheap and `Send + Sync`; the socket lives on a spawned task.
/// Construction therefore requires a Tokio runtime to be entered.
#[derive(Debug)]
pub struct DeepgramStream {
    commands: mpsc::UnboundedSender<Command>,
    closed: Arc<AtomicBool>,
    pending_samples: Arc<AtomicUsize>,
    driver_abort: tokio::task::AbortHandle,
}

impl DeepgramStream {
    /// Open a stream and return it with its event channel.
    ///
    /// Returns immediately — the socket is established on the driver task, and
    /// the first events are `State(Connecting)` then either `State(Open)` or an
    /// `Error`. Audio written before the socket is up is buffered in the replay
    /// ring and sent on connect, so callers never have to wait for readiness.
    #[must_use]
    pub fn open(config: DeepgramStreamConfig) -> (Self, mpsc::UnboundedReceiver<StreamEvent>) {
        Self::open_with_jitter(config, Box::new(ProcessJitter::new()))
    }

    /// Open a stream with an injected jitter source, for reproducible tests.
    #[must_use]
    pub fn open_with_jitter(
        config: DeepgramStreamConfig,
        jitter: Box<dyn Jitter>,
    ) -> (Self, mpsc::UnboundedReceiver<StreamEvent>) {
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let driver = Driver::new(config, event_tx, jitter);
        let task = tokio::spawn(driver.run(command_rx));
        (
            Self {
                commands: command_tx,
                closed: Arc::new(AtomicBool::new(false)),
                pending_samples: Arc::new(AtomicUsize::new(0)),
                driver_abort: task.abort_handle(),
            },
            event_rx,
        )
    }

    /// Hand 16-bit little-endian mono PCM to the provider.
    ///
    /// Never blocks and never fails: after [`close`](Self::close), or if the
    /// driver has already given up, the samples are dropped. A recorder that
    /// stalls its audio pipeline because a transcription socket is unhappy has
    /// turned a degraded transcript into a lost recording.
    pub fn write(&self, pcm: &[i16]) {
        let _ = self.write_bounded(pcm, usize::MAX);
    }

    /// Queue audio only when the queued plus in-flight samples fit `maximum`.
    /// False leaves the caller's durable replay cursor unchanged. The permit
    /// remains held through a blocked socket send, not just channel dequeue.
    pub fn write_bounded(&self, pcm: &[i16], maximum: usize) -> bool {
        if self.closed.load(Ordering::SeqCst) || self.commands.is_closed() {
            return false;
        }
        if pcm.is_empty() {
            return true;
        }
        if self
            .pending_samples
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |pending| {
                pending
                    .checked_add(pcm.len())
                    .filter(|next| *next <= maximum)
            })
            .is_err()
        {
            return false;
        }
        self.commands
            .send(Command::Audio(QueuedPcm {
                samples: pcm.to_vec(),
                pending: Arc::clone(&self.pending_samples),
            }))
            .is_ok()
    }

    /// Cancel a wedged transport immediately. The handoff controller fences
    /// old events itself; cancellation does not promise a terminal event.
    pub fn abort(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.driver_abort.abort();
    }

    /// Force Deepgram to finalize what it has (`{"type":"Finalize"}`).
    ///
    /// Resolves once the frame is on the wire, not once the final arrives — the
    /// final comes back on the event channel like any other.
    pub async fn flush(&self) -> Result<(), SttError> {
        if self.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        let (ack_tx, ack_rx) = oneshot::channel();
        if self.commands.send(Command::Flush(ack_tx)).is_err() {
            return Err(driver_gone("flush"));
        }
        ack_rx.await.map_err(|_| driver_gone("flush"))
    }

    /// Close the stream. Idempotent, as spec 7.3's conformance suite requires.
    pub async fn close(&self) -> Result<(), SttError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let (ack_tx, ack_rx) = oneshot::channel();
        if self.commands.send(Command::Close(ack_tx)).is_err() {
            // The driver already exited on its own, which is the same end state.
            return Ok(());
        }
        let _ = ack_rx.await;
        Ok(())
    }

    /// Whether [`close`](Self::close) has been called.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

fn driver_gone(operation: &str) -> SttError {
    SttError::new(
        SttErrorClass::Network,
        PROVIDER,
        "the transcription stream is no longer running",
    )
    .with_detail(format!("{operation} was issued after the driver exited"))
}

/// Why a connection ended.
enum Outcome {
    /// The application asked to stop. Terminal.
    ClientClosed,
    /// The connection broke. Retryable-ness comes from the error's class.
    Failed(SttError),
}

struct Driver {
    config: DeepgramStreamConfig,
    events: mpsc::UnboundedSender<StreamEvent>,
    normalizer: DeepgramNormalizer<UlidFactory>,
    ring: PcmRing,
    tail: TranscriptTail,
    budget: ReconnectBudget,
    jitter: Box<dyn Jitter>,
    /// End of the last utterance Deepgram finalized normally, on the **session**
    /// clock. Where replay resumes from; see the module docs for why the
    /// dangling final must not move it, and [`Driver::leg_ms`] for the
    /// conversion the replay ring needs.
    last_final_end_ms: u64,
    /// Whether the next final is expected to restate replayed audio.
    dedupe_armed: bool,
    started: Instant,
    pending_close: Option<oneshot::Sender<()>>,
}

impl Driver {
    fn new(
        config: DeepgramStreamConfig,
        events: mpsc::UnboundedSender<StreamEvent>,
        jitter: Box<dyn Jitter>,
    ) -> Self {
        let normalizer =
            DeepgramNormalizer::anchored_at(config.normalizer.clone(), config.session_offset_ms);
        let ring = PcmRing::new(config.params.sample_rate, config.replay_window_ms);
        let tail = TranscriptTail::new(config.tail_tokens);
        let budget = config.backoff.budget();
        Self {
            config,
            events,
            normalizer,
            ring,
            tail,
            budget,
            jitter,
            last_final_end_ms: 0,
            dedupe_armed: false,
            started: Instant::now(),
            pending_close: None,
        }
    }

    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) {
        self.emit(StreamEvent::State(StreamState::Connecting));

        let mut first_connection = true;
        loop {
            match self.connect().await {
                Ok(socket) => {
                    self.emit(StreamEvent::State(StreamState::Open));
                    match self.pump(socket, first_connection, &mut commands).await {
                        Outcome::ClientClosed => break,
                        Outcome::Failed(error) => {
                            let retryable = error.retryable;
                            let retry_after_ms = error.retry_after_ms;
                            self.emit(StreamEvent::Error(error));
                            if !retryable
                                || !self.backoff_then_retry(&mut commands, retry_after_ms).await
                            {
                                break;
                            }
                        }
                    }
                }
                Err(error) => {
                    let retryable = error.retryable;
                    let retry_after_ms = error.retry_after_ms;
                    self.emit(StreamEvent::Error(error));
                    if !retryable || !self.backoff_then_retry(&mut commands, retry_after_ms).await {
                        break;
                    }
                }
            }
            first_connection = false;
        }

        // Spec 7.3's conformance property: every partial is eventually
        // superseded by a final, including the one that was open when the
        // meeting ended.
        if let Some(dangling) = self.normalizer.finish()
            && !self.config.confirmed_finals_only
        {
            self.commit_final(dangling);
        }
        self.emit(StreamEvent::State(StreamState::Closed));
        if let Some(ack) = self.pending_close.take() {
            let _ = ack.send(());
        }
    }

    async fn connect(&mut self) -> Result<Socket, SttError> {
        let url = self
            .config
            .endpoint
            .url_with(&self.config.params.to_query());

        let mut request = url.into_client_request().map_err(|error| {
            SttError::new(
                SttErrorClass::BadRequest,
                PROVIDER,
                "could not build the Deepgram request",
            )
            .with_detail(error.to_string())
        })?;

        let credential =
            HeaderValue::from_str(&format!("Token {}", self.config.api_key)).map_err(|error| {
                SttError::new(
                    SttErrorClass::Auth,
                    PROVIDER,
                    "the API key cannot be sent in an HTTP header",
                )
                .with_detail(error.to_string())
            })?;
        request.headers_mut().insert(AUTHORIZATION, credential);

        match connect_async(request).await {
            Ok((socket, _response)) => Ok(socket),
            Err(error) => Err(map_transport_error(&error)),
        }
    }

    async fn pump<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        socket: WebSocketStream<S>,
        first_connection: bool,
        commands: &mut mpsc::UnboundedReceiver<Command>,
    ) -> Outcome {
        let (mut sink, mut incoming) = socket.split();

        // Read the replay position *before* finalizing the dangling partial.
        // On this leg's own clock, because that is the one the ring counts:
        // it has been running since the leg's first sample, while
        // `last_final_end_ms` is on the session clock the anchor puts it on.
        let replay = self.ring.replay_from(self.leg_ms(self.last_final_end_ms));
        if !first_connection {
            if let Some(mut dangling) = self.normalizer.reconnected_at(replay.start_ms)
                && !self.config.confirmed_finals_only
            {
                // The dangling partial goes through deduplication too. On a
                // single reconnect it never overlaps — the tail ends with the
                // previous utterance's final. But when a *second* socket dies
                // before producing any final, this partial restates the one the
                // *first* reconnect already committed, and nothing else in the
                // pipeline would catch it.
                let overlap = self.tail.overlap_with_text(&dangling.text);
                if overlap == 0 || trim_leading_tokens(&mut dangling, overlap) {
                    self.commit_final(dangling);
                }
            }
            // Confirmed mode has not published the dangling text. Trimming
            // its prefix would remove words that have never been committed.
            self.dedupe_armed = !self.config.confirmed_finals_only;
            if replay.lost_audio() {
                if self.config.confirmed_finals_only {
                    // A final from clipped replay cannot acknowledge the evicted
                    // prefix. Stop before sending it; the durable controller
                    // recovers the entire pending interval from canonical audio.
                    return Outcome::Failed(
                        SttError::new(
                            SttErrorClass::Network,
                            PROVIDER,
                            "cloud replay cannot cover all pending audio",
                        )
                        .not_retryable(format!(
                            "{} ms were evicted; durable source replay is required",
                            replay.truncated_ms,
                        )),
                    );
                }
                self.emit(StreamEvent::Error(
                    SttError::new(
                        SttErrorClass::Network,
                        PROVIDER,
                        "the outage outlived the replay buffer; some audio was not transcribed",
                    )
                    .with_detail(format!(
                        "{} ms had already been evicted from the {} ms replay ring",
                        replay.truncated_ms, self.config.replay_window_ms
                    )),
                ));
            }
        }
        if !replay.is_empty()
            && let Err(error) = sink
                .send(Message::binary(to_linear16_le(&replay.samples)))
                .await
        {
            return Outcome::Failed(map_transport_error(&error));
        }

        // Schedule from the last audio or KeepAlive write. A periodic check
        // can miss the first idle tick and leave nearly two cadences of silence.
        let keepalive = tokio::time::sleep(self.config.keepalive);
        tokio::pin!(keepalive);

        loop {
            tokio::select! {
                command = commands.recv() => {
                    match command {
                        None => return Outcome::ClientClosed,
                        Some(Command::Audio(pcm)) => {
                            self.ring.push(&pcm.samples);
                            if let Err(error) =
                                sink.send(Message::binary(to_linear16_le(&pcm.samples))).await
                            {
                                return Outcome::Failed(map_transport_error(&error));
                            }
                            keepalive.as_mut().reset(tokio::time::Instant::now() + self.config.keepalive);
                        }
                        Some(Command::Flush(ack)) => {
                            let sent = sink.send(Message::text(FINALIZE_FRAME)).await;
                            let _ = ack.send(());
                            if let Err(error) = sent {
                                return Outcome::Failed(map_transport_error(&error));
                            }
                        }
                        Some(Command::Close(ack)) => {
                            self.pending_close = Some(ack);
                            let _ = sink.send(Message::text(CLOSE_STREAM_FRAME)).await;
                            let _ = sink.send(Message::Close(None)).await;
                            return Outcome::ClientClosed;
                        }
                    }
                }
                message = incoming.next() => {
                    match message {
                        Some(Ok(Message::Text(text))) => self.handle_text(text.as_str()),
                        Some(Ok(Message::Close(frame))) => {
                            let (code, reason) = match frame {
                                Some(frame) => (u16::from(frame.code), frame.reason.as_str().to_string()),
                                None => (1005, String::new()),
                            };
                            return Outcome::Failed(map_close(code, &reason).unwrap_or_else(|| {
                                // A clean close we did not ask for is the
                                // provider ending the session, not a fault.
                                SttError::new(
                                    SttErrorClass::SessionLimit,
                                    PROVIDER,
                                    "the provider ended the transcription session",
                                )
                            }));
                        }
                        Some(Ok(_)) => {}
                        Some(Err(error)) => return Outcome::Failed(map_transport_error(&error)),
                        None => {
                            return Outcome::Failed(
                                SttError::new(
                                    SttErrorClass::Network,
                                    PROVIDER,
                                    "the transcription socket ended without closing",
                                )
                                .with_detail("the peer went away without a close frame"),
                            );
                        }
                    }
                }
                _ = &mut keepalive => {
                    if let Err(error) = sink.send(Message::text(KEEPALIVE_FRAME)).await {
                        return Outcome::Failed(map_transport_error(&error));
                    }
                    keepalive.as_mut().reset(tokio::time::Instant::now() + self.config.keepalive);
                }
            }
        }
    }

    /// Wait out the backoff, returning `false` when the stream should stop.
    ///
    /// Audio that arrives during the wait still goes into the ring, which is
    /// what makes the replay *gapless* rather than merely *prompt*.
    async fn backoff_then_retry(
        &mut self,
        commands: &mut mpsc::UnboundedReceiver<Command>,
        retry_after_ms: Option<u64>,
    ) -> bool {
        let now_ms = self.started.elapsed().as_millis() as u64;
        let Some(attempt) = self.budget.try_record(now_ms) else {
            self.emit(StreamEvent::Error(
                SttError::new(
                    SttErrorClass::Network,
                    PROVIDER,
                    "the transcription connection kept dropping; giving up on this provider",
                )
                .not_retryable(format!(
                    "{} reconnect attempts inside {} ms",
                    self.config.backoff.max_attempts, self.config.backoff.window_ms
                )),
            ));
            return false;
        };

        self.emit(StreamEvent::State(StreamState::Reconnecting));
        let delay = Duration::from_millis(
            self.config
                .backoff
                .delay_ms(attempt, self.jitter.unit())
                .max(retry_after_ms.unwrap_or(0)),
        );
        self.drain_while_waiting(delay, commands).await
    }

    async fn drain_while_waiting(
        &mut self,
        delay: Duration,
        commands: &mut mpsc::UnboundedReceiver<Command>,
    ) -> bool {
        let deadline = tokio::time::Instant::now().checked_add(delay);
        loop {
            tokio::select! {
                _ = async {
                    match deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        // An unrepresentable server deadline must not cause a
                        // panic or an early retry. Close/abort remain responsive.
                        None => std::future::pending::<()>().await,
                    }
                } => return true,
                command = commands.recv() => {
                    match command {
                        None => return false,
                        Some(Command::Audio(pcm)) => {
                            self.ring.push(&pcm.samples);
                        }
                        Some(Command::Flush(ack)) => {
                            // Nothing to finalize on a socket that is not up.
                            let _ = ack.send(());
                        }
                        Some(Command::Close(ack)) => {
                            self.pending_close = Some(ack);
                            return false;
                        }
                    }
                }
            }
        }
    }

    fn handle_text(&mut self, raw: &str) {
        if let Ok(frame) = serde_json::from_str::<DeepgramErrorFrame>(raw)
            && frame.is_error()
        {
            self.emit(StreamEvent::Error(frame.to_stt_error()));
            return;
        }

        // `push_json` classifies an unparseable frame as `server` and retryable:
        // the socket is fine, we just could not read one message, and taking the
        // meeting down over it would be a worse outcome than the missing words.
        match self.normalizer.push_json(raw) {
            Ok(Some(segment)) => self.emit_segment(segment),
            Ok(None) => {}
            Err(error) => self.emit(StreamEvent::Error(error)),
        }
    }

    /// Emit a segment, deduplicating the first final after a reconnect.
    fn emit_segment(&mut self, mut segment: TranscriptSegment) {
        if self.dedupe_armed {
            if !segment.is_final {
                // Partials over replayed audio restate text the user is already
                // looking at. Suppressing them avoids a visible rewind.
                return;
            }
            self.dedupe_armed = false;
            let overlap = self.tail.overlap_with_text(&segment.text);
            if overlap > 0 {
                let end_ms = segment.end_ms;
                if !trim_leading_tokens(&mut segment, overlap) {
                    // Wholly a replay. The audio is still accounted for, so the
                    // next replay must not start before it.
                    self.last_final_end_ms = self.last_final_end_ms.max(end_ms);
                    return;
                }
            }
        }

        if segment.is_final {
            self.last_final_end_ms = self.last_final_end_ms.max(segment.end_ms);
            self.commit_final(segment);
        } else {
            self.emit(StreamEvent::Partial(segment));
        }
    }

    /// A session-clock position on *this leg's* own audio clock (#86).
    ///
    /// The replay ring counts from this leg's first sample; the session clock
    /// counts from the earlier leg's. Everything the ring is asked about has to
    /// cross that constant, and this is the only place it does.
    fn leg_ms(&self, session_ms: u64) -> u64 {
        session_ms.saturating_sub(self.config.session_offset_ms)
    }

    /// Emit a final and remember its text for replay deduplication, without
    /// moving the replay anchor.
    fn commit_final(&mut self, segment: TranscriptSegment) {
        self.tail.push_text(&segment.text);
        self.emit(StreamEvent::Final(segment));
    }

    fn emit(&self, event: StreamEvent) {
        // The receiver being gone means the application stopped listening; the
        // driver still needs to run down its socket cleanly.
        let _ = self.events.send(event);
    }
}

/// Map a transport-level failure onto the shared taxonomy (STT-12).
#[must_use]
pub fn map_transport_error(error: &WsError) -> SttError {
    match error {
        WsError::Http(response) => {
            let status = response.status().as_u16();
            let retry_after = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok());
            let body = response
                .body()
                .as_ref()
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                .unwrap_or_default();
            map_http_status(status, retry_after, &body)
        }
        WsError::ConnectionClosed | WsError::AlreadyClosed => SttError::new(
            SttErrorClass::Network,
            PROVIDER,
            "the transcription socket is closed",
        ),
        WsError::Io(source) => SttError::new(
            SttErrorClass::Network,
            PROVIDER,
            SttErrorClass::Network.user_hint(),
        )
        .with_detail(source.to_string()),
        WsError::Tls(source) => SttError::new(
            SttErrorClass::Network,
            PROVIDER,
            "the TLS handshake with the transcription provider failed",
        )
        .with_detail(source.to_string()),
        // The abnormal-close case: the peer vanished without a close frame.
        // Transport, and retryable.
        WsError::Protocol(source) => SttError::new(
            SttErrorClass::Network,
            PROVIDER,
            "the transcription socket dropped",
        )
        .with_detail(source.to_string()),
        WsError::WriteBufferFull(_) => SttError::new(
            SttErrorClass::Network,
            PROVIDER,
            "the transcription socket could not keep up with the audio",
        ),
        WsError::Capacity(source) => SttError::new(
            SttErrorClass::BadRequest,
            PROVIDER,
            "a transcription frame exceeded the protocol limits",
        )
        .with_detail(source.to_string()),
        WsError::Url(source) => SttError::new(
            SttErrorClass::BadRequest,
            PROVIDER,
            "the transcription endpoint URL is invalid",
        )
        .with_detail(source.to_string()),
        WsError::HttpFormat(source) => SttError::new(
            SttErrorClass::BadRequest,
            PROVIDER,
            "the transcription handshake was malformed",
        )
        .with_detail(source.to_string()),
        WsError::Utf8(source) => SttError::new(
            SttErrorClass::Server,
            PROVIDER,
            "the provider sent a text frame that was not valid UTF-8",
        )
        .with_detail(source.clone()),
        WsError::AttackAttempt => SttError::new(
            SttErrorClass::Server,
            PROVIDER,
            "the transcription socket sent a frame that looked like an attack",
        ),
    }
}

#[cfg(test)]
mod keepalive_tests {
    use super::*;
    use tokio_tungstenite::tungstenite::protocol::Role;

    #[tokio::test(start_paused = true)]
    async fn keepalive_is_suppressed_while_audio_is_flowing() {
        let config = DeepgramStreamConfig::new(
            "test-key",
            DeepgramConfig::new("test-session", crate::Source::Mic),
        )
        .with_keepalive(Duration::from_millis(80));
        let (events, _receiver) = mpsc::unbounded_channel();
        let mut driver = Driver::new(config, events, Box::new(crate::FixedJitter(0.5)));
        let (commands, mut receiver) = mpsc::unbounded_channel();
        let (client, server) = tokio::io::duplex(1024);
        let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let task = tokio::spawn(async move { driver.pump(client, true, &mut receiver).await });

        // Keep the same 500 ms burst and 10 ms spacing without depending on
        // how promptly a loaded CI runner schedules the audio producer.
        let mut keepalive_count = 0;
        let mut binary_frames = 0;
        for _ in 0..50 {
            assert!(
                commands
                    .send(Command::Audio(QueuedPcm {
                        samples: vec![1],
                        pending: Arc::new(AtomicUsize::new(1)),
                    }))
                    .is_ok()
            );
            tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    let frame = server.next().await.unwrap().unwrap();
                    if frame.is_binary() {
                        binary_frames += 1;
                        break;
                    }
                    if frame == Message::text(KEEPALIVE_FRAME) {
                        keepalive_count += 1;
                    }
                }
            })
            .await
            .expect("the driver sends the queued audio");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(
            keepalive_count, 0,
            "no KeepAlive should be sent while audio keeps arriving"
        );
        assert!(binary_frames > 5);

        drop(commands);
        assert!(matches!(task.await.unwrap(), Outcome::ClientClosed));
    }

    #[tokio::test(start_paused = true)]
    async fn audio_restarts_the_keepalive_deadline() {
        let cadence = Duration::from_secs(4);
        let config = DeepgramStreamConfig::new(
            "test-key",
            DeepgramConfig::new("test-session", crate::Source::Mic),
        )
        .with_keepalive(cadence);
        let (events, _receiver) = mpsc::unbounded_channel();
        let mut driver = Driver::new(config, events, Box::new(crate::FixedJitter(0.5)));
        let (commands, mut receiver) = mpsc::unbounded_channel();
        let (client, server) = tokio::io::duplex(1024);
        let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let task = tokio::spawn(async move { driver.pump(client, true, &mut receiver).await });

        tokio::time::sleep(cadence / 2).await;
        assert!(
            commands
                .send(Command::Audio(QueuedPcm {
                    samples: vec![1],
                    pending: Arc::new(AtomicUsize::new(1)),
                }))
                .is_ok()
        );
        assert!(server.next().await.unwrap().unwrap().is_binary());
        let audio_at = tokio::time::Instant::now();

        // The old periodic check skipped its tick at t=4 s and waited
        // until t=8 s, even though the socket had been idle since t=2 s.
        let frame = tokio::time::timeout(cadence + Duration::from_secs(1), server.next())
            .await
            .expect("a KeepAlive is due one cadence after audio")
            .unwrap()
            .unwrap();
        assert_eq!(frame, Message::text(KEEPALIVE_FRAME));
        assert!(audio_at.elapsed() >= cadence);

        drop(commands);
        assert!(matches!(task.await.unwrap(), Outcome::ClientClosed));
    }
}

#[cfg(test)]
mod pending_audio_tests {
    use super::*;

    #[tokio::test]
    async fn dequeuing_does_not_release_audio_until_the_send_finishes_or_is_cancelled() {
        let (commands, mut receiver) = mpsc::unbounded_channel();
        let task = tokio::spawn(std::future::pending::<()>());
        let stream = DeepgramStream {
            commands,
            closed: Arc::new(AtomicBool::new(false)),
            pending_samples: Arc::new(AtomicUsize::new(0)),
            driver_abort: task.abort_handle(),
        };
        assert!(stream.write_bounded(&[1, 2, 3], 4));
        let in_flight = receiver.try_recv().unwrap();
        assert!(!stream.write_bounded(&[4, 5], 4));
        drop(in_flight);
        assert!(stream.write_bounded(&[4, 5], 4));
        drop(receiver);
        assert_eq!(stream.pending_samples.load(Ordering::Acquire), 0);
        assert!(!stream.write_bounded(&[6], 4));
        stream.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }
}
