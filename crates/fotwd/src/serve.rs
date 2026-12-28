//! `fotwd serve` — the loopback UI.
//!
//! Binds an ephemeral port on `127.0.0.1`, writes a 0600 state file so the
//! CLI can find the daemon, and opens the user's own browser at a one-time
//! handoff URL.
//!
//! # Why the browser rather than an embedded webview
//!
//! Devtools, zoom, extensions and a shareable second window come free, and
//! WebKit stays out of our process and off the notarisation surface. The cost
//! is that the page is reachable by every other page the user visits, which
//! is why `fotw-web` carries twelve ingress controls rather than a login form.
//!
//! # The launch URL is a one-time token, not the session secret
//!
//! `open(1)` puts its argument in the process argument vector, readable by any
//! same-user process, and the URL also lands in the browser's synced history.
//! So the URL carries a handoff token worth exactly one redemption inside
//! thirty seconds; the bearer token is handed to the page in the response body
//! and never appears in a URL.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use fotw_web::{
    DaemonState, GithubExport, StoreSource, SummarizeControl, WebServer, write_daemon_descriptor,
};

use crate::engine_control::EngineControl;
use crate::github::{GithubExporter, SystemGh};
use crate::health::Health;
// Every diagnostic in this file goes to the terminal *and* to the daemon's own
// log (#101). `diag!` is stderr, `note!` is stdout; neither redirects anything
// away from the terminal, because stderr still works fine when `fotwd serve`
// is run from one.
use crate::retention::{self, Schedule, SweepMode, Tick};
use crate::{diag, note};

/// How often the sweeper thread wakes to ask whether it may run.
///
/// Much finer than the hourly cadence itself, because the *other* question it
/// asks — "is a recording in flight" — changes on a human timescale. A sweep
/// deferred by a meeting should start shortly after the meeting ends, not at
/// the top of the next hour.
const SWEEP_POLL: Duration = Duration::from_secs(60);

/// How often auto mode asks whether a finished meeting is waiting to be
/// pushed to GitHub (issue #63).
///
/// A poll rather than a hook on the finish path: the finish path is shared
/// with the CLI and must never wait on the network, and a poll also catches
/// the meeting that finished while the daemon was down. One minute is
/// invisible next to "the meeting just ended".
const GITHUB_POLL: Duration = Duration::from_secs(60);

/// How often the enrichment backfill wakes to ask whether it may run.
///
/// Same shape as the sweeper's, and for the same reason: the cadence is
/// hourly, but the veto — "is a recording in flight" — changes on a human
/// timescale, and a pass deferred by a meeting should start shortly after the
/// meeting ends.
const BACKFILL_POLL: Duration = Duration::from_secs(60);

/// How many stranded meetings one backfill pass may enrich.
///
/// Small deliberately. Each one is a CLI invocation with a 300-second
/// deadline, and the machine this runs on is the user's laptop, not a worker
/// pool. Thirty-three meetings drain over eleven hours, which nobody notices;
/// thirty-three back to back is a fan that comes on for no reason anyone can
/// see (#74).
const BACKFILL_PER_PASS: i64 = 3;

/// Where the CLI looks for a running daemon.
#[must_use]
pub fn state_file_path(root: &Path) -> PathBuf {
    root.parent().unwrap_or(root).join("daemon.json")
}

/// The port `serve` binds when `--port` does not say otherwise.
///
/// Fixed, because the login is keyed by origin and the port is part of an
/// origin: a stable port is what makes `http://127.0.0.1:8737` a bookmark
/// that works and lets every tab share one login. A fixed port is guessable
/// by a page scanning localhost, but the port was never a security control —
/// ING-01 through ING-05 are, and a scanner that finds the port still meets
/// the bearer. `--port 0` keeps the old harder-to-find ephemeral behavior
/// for anyone who wants the trade back.
pub const DEFAULT_PORT: u16 = 8737;

/// The port `serve` should bind, taken from the command line.
///
/// Defaults to [`DEFAULT_PORT`]; `--port 0` asks for an ephemeral one.
///
/// # Errors
///
/// If `--port` is present but its value is missing, not a number, above
/// 65535, or privileged.
pub fn parse_port(args: &[String]) -> Result<u16, String> {
    let Some(at) = args.iter().position(|a| a == "--port") else {
        return Ok(DEFAULT_PORT);
    };

    // A following `--flag` is treated as absent rather than as the value:
    // `--port --print-url` must not bind whatever that parsed to.
    let raw = args
        .get(at + 1)
        .filter(|v| !v.starts_with("--"))
        .ok_or_else(|| "--port needs a number, as in `--port 8765`".to_owned())?;

    // Parsed as u32 rather than u16 so that 65536 reports the boundary
    // instead of the same "not a number" a typo produces.
    let port: u32 = raw
        .parse()
        .map_err(|_| format!("--port: `{raw}` is not a port number"))?;

    if port > u32::from(u16::MAX) {
        return Err(format!("--port: {port} is above the maximum of 65535"));
    }
    if port != 0 && port < 1024 {
        return Err(format!(
            "--port: {port} is privileged — ports below 1024 need root, and the \
             error the OS returns for that is a bare `Permission denied` that \
             never mentions the port. Pick one above 1024."
        ));
    }

    u16::try_from(port).map_err(|e| format!("--port: {e}"))
}

/// What a bare, argument-less invocation should do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BareLaunch {
    /// Print usage: a person in a terminal asking what this does.
    Usage,
    /// Start (or re-enter) the daemon and open the dashboard.
    Serve,
}

/// Decide what `fotwd` with no arguments means.
///
/// Finder launches `CFBundleExecutable` with no arguments and no terminal.
/// Printing usage to a stdout nobody can see and exiting is indistinguishable
/// from "the app doesn't open" — which is exactly how it was reported. So a
/// bare launch is the doorway when there is no terminal to read usage in, and
/// usage when there is: the same stdin test the Recovery Key ceremony uses to
/// tell a human apart from LaunchServices.
#[must_use]
pub fn bare_launch(stdin_is_terminal: bool) -> BareLaunch {
    if stdin_is_terminal {
        BareLaunch::Usage
    } else {
        BareLaunch::Serve
    }
}

/// How the page gets its handoff token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Launch {
    /// Hand the URL straight to the default browser. The token never appears
    /// anywhere the user can read it, which is the point.
    OpenBrowser,
    /// Print it, for a headless box, a remote session, or a browser that is
    /// not the default. Opt-in only: this puts a live credential into terminal
    /// scrollback, where it outlives the session that made it.
    PrintUrl,
    /// Start the server and say nothing.
    Nothing,
}

/// Ask an already-running daemon for a fresh one-time login URL.
///
/// The caller proves it may ask by presenting the bearer from the 0600 state
/// file — the same file the CLI has always read. Any failure — nothing
/// listening, a foreign service on a reused port, a stale token — is an
/// `Err`. Starting a daemon additionally requires lifetime library ownership.
///
/// # Errors
///
/// The daemon did not answer 200 with a loopback `?t=` URL.
pub async fn fetch_fresh_launch_url(port: u16, token: &str) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .post(format!("http://127.0.0.1:{port}/api/launch-url"))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if response.status().as_u16() != 200 {
        return Err(format!("not our daemon: status {}", response.status()));
    }
    let body: serde_json::Value = response.json().await.map_err(|e| e.to_string())?;
    let url = body["url"].as_str().unwrap_or_default();
    if url.starts_with(&format!("http://127.0.0.1:{port}/?t=")) {
        Ok(url.to_owned())
    } else {
        Err("the answer did not look like a launch URL".to_owned())
    }
}

/// If a daemon is already serving this library, hand back a fresh login URL
/// from it. `None` means nobody real answered and a fresh start is in order.
async fn reopen_running_ui(root: &Path) -> Option<(String, bool)> {
    let state = fotw_web::read_daemon_descriptor(&state_file_path(root)).ok()?;
    let url = fetch_fresh_launch_url(state.connection.port, &state.connection.token)
        .await
        .ok()?;
    Some((url, state.native_shell))
}

async fn reopen_for_launch(
    root: &Path,
    launch: Launch,
    native_requested: bool,
) -> Result<bool, String> {
    let Some((url, existing_native)) = reopen_running_ui(root).await else {
        return Ok(false);
    };
    match launch {
        Launch::OpenBrowser => {
            let opened = tokio::time::timeout(
                Duration::from_secs(3),
                tokio::process::Command::new("open")
                    .arg(&url)
                    .kill_on_drop(true)
                    .status(),
            )
            .await;
            match opened {
                Ok(Ok(status)) if status.success() => {
                    println!("  already running — opened a new authorized tab")
                }
                _ => println!("  already running — run `fotwd serve --print-url` for a link"),
            }
        }
        Launch::PrintUrl => {
            println!("  already running — open this once, it expires in 30s:");
            println!("{url}");
        }
        Launch::Nothing => println!("  already running"),
    }
    check_reentry_mode(native_requested, existing_native)?;
    Ok(true)
}

fn check_reentry_mode(native_requested: bool, existing_native: bool) -> Result<(), String> {
    if native_requested && !existing_native {
        Err("A dashboard-only Murmur daemon is already running. Its dashboard remains available. Finish and save its recording, quit the old fotwd process in Activity Monitor, then reopen the app for native controls.".into())
    } else {
        Ok(())
    }
}

/// Run the loopback server until the process is stopped.
///
/// Every return from here — the fatal startup, the clean stop, the second
/// click that found a daemon already running — passes through
/// [`record_exit`], which is the whole of #102.
pub async fn serve(root: PathBuf, launch: Launch, port: u16) -> Result<(), String> {
    record_exit(serve_until_stopped(root, launch, port, None).await)
}

/// Journal why `serve` is returning, and hand the outcome back untouched.
///
/// # Why the record is made here and not at the `main.rs` call site (#102)
///
/// #101 drew a boundary at `main.rs` — what it prints is CLI command output,
/// not daemon diagnostics — and that reasoning is right for `fotwd list` and
/// wrong for the daemon's own fatal exit. It is still not a reason to move the
/// boundary. `serve` has *two* call sites in `main.rs`: the subcommand, and
/// the bare double-click, which is the LaunchServices path with no stderr at
/// all and therefore the one that most needs this. A record written at one
/// call site is a record the other silently lacks, and the next caller lacks
/// it too. Written here, every caller has it and `main.rs` keeps its job:
/// print to stderr, exit non-zero.
///
/// One function rather than three lines inlined into `serve`, because this is
/// the seam a test can drive — `serve` itself cannot be called without reading
/// `db:masterkey` from the OS keychain.
///
/// The already-running path returns before the journal is installed, so
/// nothing is written for it. That is correct rather than a gap: the log
/// beside that library belongs to the daemon still living, and this process
/// did not open one.
///
/// # Errors
///
/// Whatever `serve` was about to return. This only records it.
pub fn record_exit(outcome: Result<(), String>) -> Result<(), String> {
    crate::journal::record(&crate::journal::serve_exit(&outcome));
    outcome
}

/// [`serve`]'s body: everything that can fail, in one place, so that one
/// wrapper sees every way it can end.
pub(crate) struct NativeStartup {
    pub(crate) sender:
        Option<std::sync::mpsc::SyncSender<Result<Option<crate::native_host::NativeHost>, String>>>,
    pub(crate) gate: crate::native_bridge::RenderGate,
    pub(crate) stop: crate::session::StopSignal,
    pub(crate) recorder: Option<Arc<crate::recording::DaemonRecorder>>,
}

#[cfg(target_os = "macos")]
pub(crate) async fn serve_native(
    root: PathBuf,
    launch: Launch,
    port: u16,
    mut startup: NativeStartup,
) {
    let outcome = record_exit(match std::fs::create_dir_all(&root) {
        Ok(()) => serve_until_stopped(root, launch, port, Some(&mut startup)).await,
        Err(error) => Err(format!("could not prepare the library directory: {error}")),
    });
    if let Some(recorder) = &startup.recorder {
        recorder.begin_shutdown();
        while !recorder.shutdown_status().drained() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    // Early reentry or startup failure has not delivered a native host.
    if let Some(sender) = startup.sender.take() {
        let _ = sender.send(outcome.map(|()| None));
    }
}

async fn serve_until_stopped(
    root: PathBuf,
    launch: Launch,
    port: u16,
    mut native: Option<&mut NativeStartup>,
) -> Result<(), String> {
    // Second click, not second daemon: if one is already serving, every tab
    // problem is solved by a fresh one-time link from it — no keychain read,
    // no bind, no new process. This is also what makes the app icon behave
    // like an app: launching it again brings the UI back.
    if reopen_for_launch(&root, launch, native.is_some()).await? {
        return Ok(());
    }
    // A launch URL check cannot exclude another process that has not bound yet.
    // Hold canonical-library ownership before opening keys, DB or background work
    // and retain it for this whole serving lifetime, independent of port choice.
    let owner = Arc::new(match crate::instance::InstanceOwner::acquire(&root) {
        Ok(owner) => owner,
        Err(crate::instance::InstanceError::Busy) => {
            let reopened = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if reopen_for_launch(&root, launch, native.is_some()).await? {
                        return Ok(());
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await;
            return match reopened {
                Ok(result) => result,
                Err(_) => Err(crate::instance::InstanceError::Busy.to_string()),
            };
        }
        Err(error) => return Err(error.to_string()),
    });

    // The durable half of every diagnostic below (#101). Opened before the
    // library, because "the daemon will not start" is the failure most in need
    // of a record: this process's stderr belongs to LaunchServices and is
    // discarded, and by the time anyone asks, the process is gone.
    //
    // A journal that will not open is said out loud and is never fatal. This
    // daemon's job is recording meetings; refusing to do it because it could
    // not open its own diagnostics file would have the priorities backwards.
    let log_path = match crate::journal::install(&root) {
        Ok(path) => Some(path),
        Err(e) => {
            eprintln!("  ! the daemon log is not being written: {e}");
            eprintln!("    Diagnostics stay on this terminal's stderr only.");
            None
        }
    };
    crate::journal::record(&crate::journal::serve_starting(std::process::id(), &root));

    // Named rather than propagated bare, because the message that comes back
    // is about a keychain or a recovery file and never says which of the
    // daemon's steps was asking. In the journal this is the difference between
    // "it died before the library" and "it died after" (#102).
    let db = crate::open_library(&root).map_err(|e| format!("could not open the library: {e}"))?;
    // Not fatal: the repair already happened inside the migration, and this
    // is only the report of it.
    for line in crate::journal::ownership_repaired(&db.ownership_repairs().unwrap_or_default()) {
        crate::journal::record(&line);
    }
    let source = Arc::new(StoreSource::new(db));

    // 0 — the default — means the OS picks. A fixed port is guessable by a
    // page scanning localhost, and the ephemeral port is one more thing an
    // attacker has to find even though it is not itself a security control;
    // `--port` trades that away for an origin the browser can remember. See
    // `parse_port`.
    // The live-transcript producer (#61). The hub, its flusher and the
    // WebSocket have existed since the UI shipped; this closure is the first
    // thing in production to feed them. Deltas carry the session id — persist
    // mints the library id only at the end, and the renderer does not read
    // the id anyway. The library id reaches the client separately, on the
    // `meeting_ready` frame the second tap below sends (#78).
    //
    // Late-bound because the hub lives inside the state that `bind` creates,
    // and the recorder must exist before `bind` is called. Until the slot is
    // filled the tap drops segments — which is a window nothing can occupy: a
    // recording can only be started over HTTP, and HTTP is not served yet.
    let hub_slot: Arc<std::sync::OnceLock<Arc<fotw_web::DeltaHub>>> =
        Arc::new(std::sync::OnceLock::new());
    let hub_for_tap = Arc::clone(&hub_slot);
    let hub_for_ready = Arc::clone(&hub_slot);
    // The library-changed producer (#78), through the same late-bound slot for
    // the same reason. Nothing told an open dashboard that a meeting had
    // finished, so the list stayed stale until the tab was reloaded: three of
    // `loadMeetings()`'s four call sites cannot fire on a stop, and `resync`
    // fires only when a client is more than `BACKLOG` frames behind.
    let on_ready =
        crate::recording::ReadyTap::with_session(move |meeting_id, reason, session_id| {
            let Some(hub) = hub_for_ready.get() else {
                return;
            };
            hub.announce_session_ready(meeting_id, reason, session_id);
        });
    // `Delta.idx` is documented as the index within *the* transcript, so the
    // counter resets when the session changes — a daemon-lifetime counter
    // would leak how many segments earlier meetings produced.
    // Session-keyed live state: the delta index, and a short window of
    // recent SYSTEM finals for the live half of the cross-leg dedupe. The
    // persist-time pass is authoritative; this one keeps speaker echo off
    // the screen while the meeting runs. A mic final that arrives BEFORE
    // its system counterpart (the observed skew direction) leaks here and
    // is cleaned at persist, which the `meeting_ready` refresh then shows.
    struct LiveTap {
        session: String,
        next_idx: i64,
        /// `(end_ms, classed tokens)` of recent system finals.
        recent_system: std::collections::VecDeque<(u64, Vec<String>)>,
    }
    let tap_state = Arc::new(std::sync::Mutex::new(LiveTap {
        session: String::new(),
        next_idx: 0,
        recent_system: std::collections::VecDeque::new(),
    }));
    let on_segment = crate::session::SegmentTap::new(move |seg, kind| {
        let Some(hub) = hub_for_tap.get() else { return };
        match kind {
            crate::session::TapKind::Final => {
                let mut guard = tap_state.lock().unwrap_or_else(|e| e.into_inner());
                if guard.session != seg.session_id {
                    guard.session = seg.session_id.clone();
                    guard.next_idx = 0;
                    guard.recent_system.clear();
                }
                match seg.source {
                    fotw_stt::Source::System => {
                        guard
                            .recent_system
                            .push_back((seg.end_ms, crate::session::dedupe_tokens(&seg.text)));
                        // Bounded both ways: count and age.
                        while guard.recent_system.len() > 8 {
                            guard.recent_system.pop_front();
                        }
                        let horizon = seg.end_ms.saturating_sub(20_000);
                        while guard
                            .recent_system
                            .front()
                            .is_some_and(|(end, _)| *end < horizon)
                        {
                            guard.recent_system.pop_front();
                        }
                    }
                    fotw_stt::Source::Mic => {
                        if crate::session::echoes_recent(
                            &seg.text,
                            guard.recent_system.iter().map(|(_, t)| t.as_slice()),
                        ) {
                            // Suppressed: skip the publish AND the index — a
                            // hole in `Delta.idx` would break its documented
                            // "index within the transcript" meaning. The
                            // renderer's pending mic row would otherwise
                            // strand the last echo partial on screen, so an
                            // empty partial clears it.
                            hub.publish(fotw_web::Delta {
                                text: String::new(),
                                ..delta_partial(seg)
                            });
                            return;
                        }
                    }
                }
                let idx = guard.next_idx;
                guard.next_idx += 1;
                hub.publish(delta_from(idx, seg));
            }
            // Partials take no index — they are revisions, not rows. The
            // renderer keeps one in-progress line per channel and replaces
            // it on every revision; the final then lands as a real row.
            crate::session::TapKind::Partial => hub.publish(delta_partial(seg)),
        }
    });

    // The recorder is what turns the read-only library viewer into something
    // that can start a meeting. It needs the runtime handle because `start()`
    // is called from a blocking pool thread and has to spawn the session task
    // back onto the runtime.
    let recorder = crate::recording::DaemonRecorder::new(
        root.clone(),
        tokio::runtime::Handle::current(),
        on_segment,
        on_ready,
    );
    let recorder = Arc::new(if let Some(startup) = native.as_deref() {
        recorder.with_start_visibility(startup.gate.admission())
    } else {
        recorder
    });
    if let Some(startup) = native.as_deref_mut() {
        startup.recorder = Some(recorder.clone());
    }

    // Attendee release (#326 5.3): no send is in flight at startup, so any
    // attachment temp file is a leftover from a crash. Codes only (D15).
    if let Err(e) = crate::release::sweep_temp(root.parent().unwrap_or(&root)) {
        diag!(
            "  ! release: temp sweep failed ({})",
            e.raw_os_error()
                .map_or_else(|| "io".to_owned(), |n| format!("os_{n}"))
        );
    }
    // The release worker and its controls (#326). The preparer resolves the
    // configured engine per call, so release can be switched on before an
    // engine exists; the worker pauses `engine_unavailable` until one does.
    let release = crate::secrets::keystore().ok().and_then(|store| {
        let preparer: Arc<dyn crate::release::types::Preparer> = Arc::new(
            crate::release::engine_preparer::EnginePreparer::new(store, root.clone()),
        );
        start_release(&root, Some(preparer))
    });

    // The GitHub export target (issue #63). Its own library connection, as
    // the sweeper has one, so a push never holds the UI's mutex through a
    // subprocess. Non-fatal on purpose: a UI without the export section
    // beats a UI that will not open — and the second open failing right
    // after the first succeeded is a story worth printing.
    let github = match crate::open_library(&root) {
        Ok(db) => Some(Arc::new(GithubExporter::new(
            db,
            root.clone(),
            Arc::new(SystemGh),
        ))),
        Err(e) => {
            diag!("  ! GitHub export is not available: {e}");
            None
        }
    };
    // #101's `GET /api/health`. Its own library connection, for the queue
    // depth alone, and absent rather than fatal on the same terms as every
    // other control here: a dashboard that cannot say what the daemon is doing
    // beats one that will not open. When it is absent the endpoint is the same
    // bare 404 as a build that never had it (ING-09), and the journal still
    // carries the whole story.
    let health = match crate::open_library(&root) {
        Ok(db) => Some(Arc::new(Health::new(log_path.map(Path::to_path_buf), db))),
        Err(e) => {
            diag!("  ! the daemon health surface is not available: {e}");
            None
        }
    };

    if let Some(exporter) = &github {
        spawn_github_pusher(Arc::clone(exporter), health.clone());
    }

    // The engine settings pane (issue #74). Its own library connection for the
    // same reason the exporter has one, and non-fatal for the same reason: a
    // dashboard without the engine section beats a dashboard that will not
    // open, and the section's absence is a bare 404 the page already handles.
    let summarize = match crate::open_library(&root).and_then(|db| {
        crate::secrets::keystore()
            .map_err(|e| e.to_string())
            .map(|s| (db, s))
    }) {
        Ok((db, store)) => Some(Arc::new(EngineControl::new(db, store))),
        Err(e) => {
            diag!("  ! the summarization settings are not available: {e}");
            None
        }
    };

    let server = WebServer::bind_with_all_controls(
        port,
        source,
        Some(Arc::clone(&recorder) as Arc<dyn fotw_web::RecorderControl>),
        github.map(|g| g as Arc<dyn GithubExport>),
        summarize.map(|s| s as Arc<dyn SummarizeControl>),
    )
    .await
    .map_err(|e| format!("could not bind 127.0.0.1: {e}"))?;

    // Retain this guard through serve(): shutdown revokes automatic output,
    // while any blocked native worker retains its own admission until cleanup.
    let _speech_startup = if let Ok(db) = crate::open_library(&root) {
        match crate::speech_recovery::SavedSpeechRecovery::new(
            db,
            root.parent().unwrap_or(&root).to_owned(),
        )
        .install(server.state())
        {
            Ok(pass) => pass,
            Err(error) => {
                diag!("  ! automatic local speech recovery could not start: {error}");
                None // Manual recovery remains registered and audio is retained.
            }
        }
    } else {
        None
    };

    server
        .state()
        .set_model_setup(Arc::new(crate::model_setup_control::DashboardModels::new(
            root.parent().unwrap_or(&root).to_owned(),
        )));
    // Calendar settings (#295 follow-up): Apple Calendar status and the
    // optional Google connection through Composio.
    if let (Ok(db), Ok(store)) = (crate::open_library(&root), crate::secrets::keystore()) {
        server.state().set_calendar(Arc::new(
            crate::calendar::composio::CalendarSettingsControl::new(
                db,
                store,
                Arc::new(crate::calendar::composio::ReqwestHttp::default()),
            ),
        ));
    }
    if let Ok(db) = crate::open_library(&root) {
        server
            .state()
            .set_speech(Arc::new(crate::speech_control::SpeechSettingsControl::new(
                db,
                root.parent().unwrap_or(&root).to_owned(),
            )));
    }

    if let (Ok(db), Ok(store)) = (crate::open_library(&root), crate::secrets::keystore()) {
        server
            .state()
            .set_documents(Arc::new(crate::documents::Documents::new(db, store)));
    }

    if let Some(release) = release {
        server.state().set_release(release);
    }

    if let Ok(db) = crate::open_library(&root) {
        server
            .state()
            .set_capture(Arc::new(crate::capture_settings::SettingsControl::new(db)));
    }
    if let Ok(db) = crate::open_library(&root) {
        server
            .state()
            .set_retention(Arc::new(crate::retention::MeetingRetentionControl::new(db)));
    }

    // Share by email (#372). The startup sweep runs here and only here: a CLI
    // or `fotwd mcp` opening the library must never mark a live send unknown.
    if let Ok(mut db) = crate::open_library(&root) {
        let data_root = root.parent().unwrap_or(&root).to_owned();
        crate::share::send::startup_sweep(&mut db, &data_root);
        let calendar_root = root.clone();
        server
            .state()
            .set_share(Arc::new(crate::share::control::ShareService::new(
                db,
                data_root,
                Arc::new(crate::release::SystemGws::default()),
                Arc::new(crate::share::suggest::GwsPeople),
                Arc::new(move || crate::calendar::for_library_root(&calendar_root)),
                Arc::new(fotw_store::now_ms),
            )));
    }

    // Talk to this meeting (#372 D12): its own library connection, used only
    // to confirm the meeting exists before Terminal is asked to open.
    if let Ok(db) = crate::open_library(&root) {
        server
            .state()
            .set_talk(Arc::new(crate::talk::TalkService::new(db, root.clone())));
    }

    // The post-meeting cleanup (#246): one worker, resuming whatever a
    // previous daemon left, which the recording tail waits on before it
    // summarizes. Its own library connections, like every control here.
    let cleanup = {
        let data_root = root.parent().unwrap_or(&root).to_owned();
        let library = root.clone();
        let open: crate::post_pass::controller::OpenLibrary =
            Arc::new(move || crate::open_library(&library));
        let engine_root = data_root.clone();
        let factory: crate::post_pass::controller::EngineFactory = Arc::new(move || {
            let data_root = engine_root.clone();
            Box::pin(async move {
                crate::post_pass::speechd_engine::HelperEngine::prepare(&data_root)
                    .await
                    .map(|engine| Arc::new(engine) as Arc<dyn crate::post_pass::engine::PassEngine>)
            })
        });
        let hub_for_cleanup = Arc::clone(&hub_slot);
        let controller = crate::post_pass::controller::Controller::new(
            &data_root,
            open,
            factory,
            crate::post_pass::speechd_engine::plan(),
            Box::new(move |meeting| {
                if let Some(hub) = hub_for_cleanup.get() {
                    hub.announce_meeting_ready(meeting, fotw_web::MeetingReadyReason::Cleaned);
                }
            }),
        );
        recorder.set_post_pass(Arc::clone(&controller));
        // A recording owns the machine and the helper: cleanup waits between
        // windows until the recorder's slot is free again.
        let busy_recorder = Arc::clone(&recorder);
        controller.set_busy(Box::new(move || busy_recorder.is_busy()));
        if let Ok(db) = crate::open_library(&root) {
            server
                .state()
                .set_cleanup(Arc::new(crate::post_pass::web::DashboardCleanup::new(
                    db,
                    Arc::clone(&controller) as Arc<dyn crate::post_pass::web::JobActions>,
                )));
        }
        controller
    };
    let _cleanup_worker = cleanup.start();

    let addr = server.addr();
    let state = server.state().clone();

    // Deltas are broadcast at 10 Hz rather than per word: a two-hour meeting
    // is ~20k words, and one message each would swamp the socket and the DOM.
    let hub = state.hub();
    let _flusher = hub.spawn_flusher();

    // The live-transcript tap can publish from here on.
    let _ = hub_slot.set(Arc::clone(hub));

    // Late-bound for the reason `AppState::set_health` records: what it
    // reports includes the port that was just bound and the log this process
    // opened, neither of which existed when the state was constructed. Nothing
    // can call the endpoint yet — `serve()` is below.
    if let Some(health) = &health {
        state.set_health(Arc::clone(health) as Arc<dyn fotw_web::DaemonHealth>);
    }

    // §9.5's sweeper, and issue #41's "on app start and hourly". Started
    // before the URL is printed so a daemon that is killed a second later
    // still finished whatever promotion the last run interrupted.
    //
    // Non-fatal on purpose: a sweeper that cannot start is a disk that fills
    // slowly, which is a far smaller problem than a UI that will not open at
    // all. It is said out loud rather than swallowed.
    if let Err(e) = spawn_sweeper(&root, health.clone()) {
        diag!("  ! retention is not running: {e}");
        diag!("    Audio will accumulate. `fotwd retention` shows what is on disk.");
    }

    // Issue #74's backfill. Non-fatal on the same terms: a library that misses
    // this keeps its meetings and can still be summarised by hand.
    if let Err(e) = spawn_enrich_backfill(&root, health.clone()) {
        diag!("  ! the summary backfill is not running: {e}");
        diag!("    Meetings that missed enrichment stay unsummarised until");
        diag!("    `fotwd summarize <id>` is run for each of them.");
    }

    let daemon = DaemonState {
        port: addr.port(),
        token: state.policy().secret().expose_hex(),
    };
    let path = state_file_path(&root);
    write_daemon_descriptor(
        &path,
        &fotw_web::DaemonDescriptor {
            connection: daemon,
            native_shell: native.is_some(),
        },
    )
    .map_err(|e| format!("writing {}: {e}", path.display()))?;

    // macOS attributes a system-audio grant to the responsible process, which
    // for a daemon started from a shell is the terminal. Saying so here is the
    // difference between a user seeing a warning and a user getting a silent
    // recording they only discover afterwards.
    if !crate::recording::DaemonRecorder::launched_as_app() {
        println!("  ! Start will record through this terminal's audio grant, not");
        println!("    Murmur's. For a real meeting, launch the bundle:");
        println!("      open -a Murmur.app --args serve --port <n>");
    }

    println!("  listening  : http://{addr}");
    println!("  state file : {} (0600)", path.display());
    // Printed beside the state file because it is the same kind of fact: a
    // path a person needs when the daemon is not in front of them. `tail -f`
    // on it is the answer to the question that cost a misdiagnosis (#101).
    if let Some(log) = log_path {
        println!("  log        : {} (0600)", log.display());
    }
    crate::journal::record(&format!("daemon   : listening on {addr}"));
    // Calendar naming (#295). Asked here, once, because a lookup runs during a
    // save and must never be the thing that raises a system dialog. On its own
    // thread: the dialog waits on a person. Only from the signed `.app`, which
    // is what the grant belongs to; a test binary must never prompt.
    #[cfg(target_os = "macos")]
    if crate::recording::DaemonRecorder::launched_as_app() {
        spawn_calendar_access_request();
    }

    match launch {
        Launch::OpenBrowser => {
            let url = state.launch_url();
            // Deliberately not printed: it carries the handoff token, and a
            // terminal scrollback is a place secrets survive.
            let opened = tokio::time::timeout(
                Duration::from_secs(3),
                tokio::process::Command::new("open")
                    .arg(&url)
                    .kill_on_drop(true)
                    .status(),
            )
            .await;
            match opened {
                Ok(Ok(status)) if status.success() => println!("  opened your browser"),
                _ => println!("  could not open a browser — run `fotwd serve --print-url`"),
            }
        }
        Launch::PrintUrl => {
            println!("  open this once, it expires in 30s:");
            print_launch_url(&state);
        }
        Launch::Nothing => {}
    }

    println!();
    println!("  Ctrl-C to stop.");
    // A daemon that stopped serving stopped for a reason, and the reason is
    // the last thing the log should hold — `record_exit` writes it, here as at
    // every other way out of this function.
    if let Some(startup) = native {
        let (actions, requests) = std::sync::mpsc::sync_channel(4);
        let (feedback, feedback_receiver) = std::sync::mpsc::sync_channel(4);
        // Whatever the dictation setting: agent voice uses this CLI too.
        #[cfg(all(target_os = "macos", feature = "dictation"))]
        if let (Some(home), Ok(exe)) = (std::env::var_os("HOME"), std::env::current_exe()) {
            crate::dictation::repoint_cli(
                &Path::new(&home).join(".local/bin/murmur"),
                &exe.with_file_name("murmur"),
                murmur::bundle::identifier,
            );
        }
        #[cfg(all(target_os = "macos", feature = "dictation"))]
        let dictation = dictation_config(&root, Arc::clone(&recorder), &state, &cleanup);
        let bridge = crate::native_bridge::RecorderBridge::spawn(recorder, startup.gate.clone())?;
        let home = std::env::var("FOTW_JURISDICTION").unwrap_or_else(|_| "US-CA".into());
        let notice = crate::consent::Rules::builtin()
            .escalate(&crate::consent::JurisdictionSignals::home(&home))
            .user_text();
        let host = crate::native_host::NativeHost::new(
            bridge,
            fotw_shell::HotkeyMap::defaults(),
            notice,
            actions,
        )
        .with_owner(owner.clone())
        .with_feedback(feedback_receiver);
        #[cfg(all(target_os = "macos", feature = "dictation"))]
        let host = host.with_dictation(dictation);
        // Load before starting the read-only sampler. Corrupt saved suppression
        // must not silently re-enable automatic offers; manual Start still works.
        let host = match crate::open_library(&root).and_then(|db| {
            crate::detection_preferences::DetectionPreferences::spawn(
                db,
                crate::audit::AuditLog::at(&root),
            )
        }) {
            Ok(preferences) => host
                .with_detection(crate::native_detection::spawn(
                    Arc::new(fotw_audio::platform::host()),
                    startup.stop.clone(),
                    crate::detect::DetectorConfig {
                        home_jurisdiction: home,
                        ..Default::default()
                    },
                ))
                .with_detection_preferences(preferences),
            Err(error) => {
                diag!("  ! automatic meeting prompts are disabled: {error}");
                host.with_detection_error(
                    "Automatic meeting prompts are disabled because saved detection preferences could not be loaded. Manual Start remains available.".into()
                )
            }
        };
        startup
            .sender
            .take()
            .ok_or_else(|| "native startup reply was already delivered".to_owned())?
            .send(Ok(Some(host)))
            .map_err(|_| "native event loop closed during initialization".to_owned())?;
        let stop = startup.stop.clone();
        tokio::spawn(crate::native_actions::run(
            requests,
            feedback,
            state.clone(),
            root,
            stop.clone(),
        ));
        tokio::select! {
            outcome = server.serve() => outcome.map_err(|e| format!("server: {e}")),
            () = stop.wait() => Ok(()),
        }
    } else {
        server.serve().await.map_err(|e| format!("server: {e}"))
    }
}

/// Start attendee release (#326, #331) for the library at `root`: the
/// prepare loop (every 60 s) and the send loop (every 15 s), on their own
/// threads and their own library connection, and the control the web layer
/// serves. Rows left in `sending` by a previous daemon go to review first.
///
/// Nothing starts without a `preparer` (cut, summary, render and review,
/// #329/#330): release is then simply absent, and `None` is returned.
/// Non-fatal like every other control here; codes only in the log (D15).
#[must_use]
pub fn start_release(
    root: &Path,
    preparer: Option<Arc<dyn crate::release::types::Preparer>>,
) -> Option<Arc<dyn fotw_web::release::ReleaseControl>> {
    use crate::release::worker::{
        Clock, Deps, PREPARE_INTERVAL, ResolvedEnginePolicy, SEND_INTERVAL, Worker,
    };
    let preparer = preparer?;
    let db = match crate::open_library(root) {
        Ok(db) => Arc::new(std::sync::Mutex::new(db)),
        Err(_) => {
            diag!("  ! release: not started (library_unavailable)");
            return None;
        }
    };
    let clock: Clock = Arc::new(fotw_store::now_ms);
    let runner: Arc<dyn crate::release::MailRunner> =
        Arc::new(crate::release::SystemGws::default());
    let policy: Arc<dyn crate::release::worker::PolicyCheck> = Arc::new(ResolvedEnginePolicy);
    let calendar_root = root.to_owned();
    let worker = Arc::new(Worker::new(Deps {
        db: Arc::clone(&db),
        library: root.parent().unwrap_or(root).to_owned(),
        preparer: Arc::clone(&preparer),
        runner: Arc::clone(&runner),
        calendar: Arc::new(move || crate::calendar::for_library_root(&calendar_root)),
        policy: Arc::clone(&policy),
        clock: Arc::clone(&clock),
    }));
    worker.recover();
    let control =
        crate::release::control::Control::new(db, runner, policy, preparer, clock, worker.pauses());

    let preparing = Arc::clone(&worker);
    let prepare = std::thread::Builder::new()
        .name("fotw-release-prepare".into())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                diag!("  ! release: prepare loop not started (runtime_failed)");
                return;
            };
            loop {
                runtime.block_on(preparing.prepare_pass());
                std::thread::sleep(PREPARE_INTERVAL);
            }
        });
    let sending = Arc::clone(&worker);
    let send = std::thread::Builder::new()
        .name("fotw-release-send".into())
        .spawn(move || {
            loop {
                sending.send_tick();
                std::thread::sleep(SEND_INTERVAL);
            }
        });
    if prepare.is_err() || send.is_err() {
        diag!("  ! release: worker threads not started (spawn_failed)");
    }
    Some(Arc::new(control))
}

/// Start the auto-push worker on its own thread.
///
/// The same shape as the sweeper below, for the same reasons: everything it
/// does is blocking — SQLite, then a subprocess — and it is a long-lived
/// loop, not a unit of work. When manual mode or a disabled target makes
/// `auto_push_pending` a no-op, the loop is one settings read a minute.
///
/// # Why the log gets a line and the terminal does not (#101)
///
/// A round that pushed nothing is the overwhelmingly common case, and printing
/// it once a minute would make `fotwd serve` unreadable. But the *same*
/// silence is what a dead thread produces, and telling those apart from
/// outside is the whole of this issue. A [`Pulse`](crate::journal::Pulse)
/// resolves it: the answer goes to the journal when it changes, and once an
/// hour when it does not.
/// What the native host needs to run dictation in this process (#448): the
/// setting, decided now if this is the first launch that has one, and the
/// gate on restarts.
#[cfg(all(target_os = "macos", feature = "dictation"))]
fn dictation_config(
    root: &Path,
    recorder: Arc<crate::recording::DaemonRecorder>,
    state: &fotw_web::AppState,
    cleanup: &Arc<crate::post_pass::controller::Controller>,
) -> crate::dictation_macos::Config {
    use crate::dictation::SETTING_KEY;
    let cleanup = Arc::clone(cleanup);
    let models = state.model_setup();
    let gate = crate::quiescence::Quiescence::new(recorder)
        .also("cleanup", move || cleanup.running())
        .also("model install", move || {
            models
                .as_ref()
                .is_some_and(|models| models.read().job.worker_running)
        });
    // Read before any dictation code runs, so nothing dictation writes can
    // influence the first value (D8).
    let enabled = crate::open_library(root).is_ok_and(|mut db| {
        let stored = db.get_setting(SETTING_KEY).map_err(|e| e.to_string());
        crate::dictation::load_setting(stored, crate::dictation_macos::old_murmur, |json| {
            db.put_setting(SETTING_KEY, json).map_err(|e| e.to_string())
        })
    });
    crate::dictation_macos::Config {
        enabled,
        gate: Arc::new(gate),
        root: root.to_owned(),
    }
}

fn spawn_github_pusher(exporter: Arc<GithubExporter>, health: Option<Arc<Health>>) {
    if let Err(e) = std::thread::Builder::new()
        .name("fotw-github".into())
        .spawn(move || {
            let mut pulse = crate::journal::Pulse::hourly();
            loop {
                // Sync the OKF bundle (index.md/log.md) once per batch, not
                // once per meeting: a backlog of 200 pushes should rewrite the
                // index once, not 200 times.
                let pushed = exporter.auto_push_pending();
                if pushed > 0
                    && let Err(e) = fotw_web::GithubExport::sync_bundle(exporter.as_ref())
                {
                    diag!("  ! pushed meetings, but could not sync the bundle index: {e}");
                }
                let now = fotw_store::now_ms().max(0) as u64;
                let summary = if pushed == 0 {
                    "nothing owed".to_owned()
                } else {
                    format!("{pushed} meeting(s) pushed")
                };
                // The health surface takes every round, unpulsed: its whole
                // job is "when did this last happen", and a suppressed line
                // would make a working pusher look an hour stale.
                if let Some(health) = &health {
                    health.note_github(&summary);
                }
                let line = format!("github   : push round — {summary}");
                if pulse.due(now, &line) {
                    crate::journal::record(&line);
                }
                std::thread::sleep(GITHUB_POLL);
            }
        })
    {
        // Worth a line, not a refusal: manual pushes still work.
        diag!("  ! automatic GitHub pushes are not running: {e}");
    }
}

/// Start the enrichment backfill.
///
/// # Why a tokio task and not a thread
///
/// The other two background loops here are threads because everything they do
/// blocks. This one does not: enrichment is `async` all the way down — it
/// awaits a subprocess with a deadline — so a thread would need a runtime of
/// its own to drive it. It spends almost all of its life parked on a timer.
///
/// # Why a second connection
///
/// Same as the sweeper's: the UI's `Db` is sealed inside `StoreSource`'s mutex
/// with no accessor, and §9.1's `busy_timeout = 5000` exists for exactly this
/// — a second writer touching a handful of rows once an hour.
fn spawn_enrich_backfill(root: &Path, health: Option<Arc<Health>>) -> Result<(), String> {
    let sessions = root.to_path_buf();
    let mut db = crate::open_library(root)?;
    let store = crate::secrets::keystore().map_err(|e| e.to_string())?;

    // Resolved once here, so the answer to "what engine is this daemon using"
    // is right from the moment it starts rather than an hour later at the
    // first pass. Every pass refreshes it — which is also how a change made in
    // the settings pane reaches the health surface.
    let engine = crate::engine::resolve_engine_detailed(store, &db).label();
    crate::journal::record(&format!("daemon   : summarize engine resolves to {engine}"));
    if let Some(health) = &health {
        health.note_engine(&engine);
    }

    tokio::spawn(async move {
        // The legacy-title sweep, before the first tick and never again (#88).
        //
        // Here rather than inside the hourly body because it is not a
        // recurring question: it reads transcripts and compares strings, it
        // reaches no engine, and it marks the library done. It also has to run
        // *without* one — `backfill_once` returns immediately when nothing is
        // configured, and a library whose engine arrives next month still
        // wants its legacy titles classified today, so that when the engine
        // does arrive they are already replaceable.
        if let Some(found) = crate::enrich::adopt_legacy_titles_once(&mut db) {
            for problem in &found.problems {
                diag!("  ! {problem}");
            }
            crate::journal::record(&format!(
                "backfill : legacy-title sweep — {} scanned, {} adopted, {} problem(s)",
                found.scanned,
                found.adopted.len(),
                found.problems.len()
            ));
            if !found.adopted.is_empty() {
                note!(
                    "  recovered  : {} meeting(s) named by an older build can be re-titled again \
                     — `fotwd retitle-legacy --apply` to do it now",
                    found.adopted.len()
                );
            }
        }

        let mut schedule = Schedule::hourly();
        // The held state is a pulse rather than a line per poll: a two-hour
        // meeting would otherwise contribute 120 identical lines, and the fact
        // worth recording is that the backfill is deferred, not that it was
        // deferred again a minute later.
        let mut held = crate::journal::Pulse::hourly();
        loop {
            let now = fotw_store::now_ms().max(0) as u64;
            // The same veto the sweeper honours, and never overridden by how
            // long it has been: a CLI invocation is a subprocess, and
            // competing with a live capture is how buffers get dropped.
            let recording = retention::recording_in_flight(&sessions, now);
            // What gave way to the recording resumes when it ends.
            let put_off = || db.meetings().any_deferred_summary().unwrap_or(false);
            match schedule.poll_resuming(now, recording, put_off) {
                Tick::Run => {
                    // Every line of the pass itself — that it started, what it
                    // selected, what each meeting cost and how it ended — is
                    // written inside `backfill_once`, where the loop is.
                    let pass =
                        crate::enrich::backfill_once(&mut db, store, BACKFILL_PER_PASS).await;
                    if let Some(health) = &health {
                        health.note_backfill(&pass);
                    }
                    if pass.summarised > 0 {
                        // Loud on the terminal only when it did something, like
                        // the sweeper. The journal has the rest.
                        note!(
                            "  summarised : {} meeting(s) that had been missed",
                            pass.summarised
                        );
                    }
                }
                Tick::HeldForRecording => {
                    if held.due(now, "held") {
                        crate::journal::record(
                            "backfill : due, but held — a recording is in flight",
                        );
                    }
                }
                Tick::Waiting { .. } => {}
            }
            tokio::time::sleep(BACKFILL_POLL).await;
        }
    });
    Ok(())
}

/// Start the retention sweeper on its own thread.
///
/// # Why a thread and not a tokio task
///
/// Everything the sweeper does is blocking: SQLite queries, `stat`, `unlink`.
/// On a runtime worker that would stall the UI's request handling for the
/// length of a sweep. `spawn_blocking` would work too, but the sweeper is a
/// long-lived loop rather than a unit of work, and parking a blocking-pool
/// slot forever is a worse shape than one dedicated thread.
///
/// # Why a second connection
///
/// The UI's [`Db`](fotw_store::Db) is sealed inside `StoreSource`'s mutex with
/// no accessor. SQLite in WAL mode serialises writers and `Db::open` sets
/// `busy_timeout = 5000` (§9.1), so a second writer that touches a handful of
/// rows once an hour is exactly the case that setting exists for.
fn spawn_sweeper(root: &Path, health: Option<Arc<Health>>) -> Result<(), String> {
    let sessions = root.to_path_buf();
    let data_root = sessions.parent().unwrap_or(&sessions).to_path_buf();
    let mut db = crate::open_library(root)?;

    std::thread::Builder::new()
        .name("fotw-sweeper".into())
        .spawn(move || {
            let mut schedule = Schedule::hourly();
            let mut held = crate::journal::Pulse::hourly();
            loop {
                let now = fotw_store::now_ms().max(0) as u64;
                // The veto, checked every time and never overridden by how
                // long it has been. Competing for disk I/O with a live capture
                // is how buffers get dropped.
                let recording = retention::recording_in_flight(&sessions, now);
                match schedule.poll(now, recording) {
                    Tick::Run => {
                        let summary = sweep_once(&mut db, &data_root);
                        if let Some(health) = &health {
                            health.note_retention(&summary);
                        }
                    }
                    // Pulsed for the backfill's reason: a long meeting would
                    // otherwise write this line sixty times an hour.
                    Tick::HeldForRecording => {
                        if held.due(now, "held") {
                            crate::journal::record(
                                "retention: due, but held — a recording is in flight",
                            );
                        }
                    }
                    Tick::Waiting { .. } => {}
                }
                std::thread::sleep(SWEEP_POLL);
            }
        })
        .map_err(|e| format!("could not start the retention sweeper: {e}"))?;
    Ok(())
}

/// One pass: finish interrupted promotions, then apply the retention policy.
///
/// Loud about everything irreversible and quiet about everything else on the
/// **terminal**: a sweep that deletes nothing — the overwhelmingly common case
/// — prints nothing, so the lines that do appear are all deletions.
///
/// The journal is the other way round (#101). Cheap silence is a feature for a
/// terminal and a bug for a log, so every sweep writes one line saying it ran
/// and what it concluded, and every eviction writes its own line — a deletion
/// is the one thing here that cannot be recovered by running it again, and the
/// evidence that it happened has to outlive the process that did it.
fn sweep_once(db: &mut fotw_store::Db, data_root: &Path) -> String {
    if let Err(error) = retention::settings(db) {
        diag!("  ! retention sweep skipped: {error}");
        return format!("sweep skipped: {error}");
    }
    let mut archived = 0usize;
    for outcome in retention::resume_promotions(db, data_root) {
        match outcome {
            Ok(p) => {
                archived += 1;
                // `rel_dir` is `media/<yyyy>/<mm>/<meeting_id>` — an id and two
                // numbers, with no title anywhere in it (§10).
                note!("  archived   : {} ({} bytes)", p.rel_dir, p.bytes());
            }
            Err(e) => diag!("  ! could not archive a pending session: {e}"),
        }
    }

    let now = fotw_store::now_ms().max(0) as u64;
    // Whole-meeting deadlines are frozen at capture. The audio-only planner
    // independently protects material still needed for transcription.
    match retention::sweep(db, data_root, now, SweepMode::Apply) {
        Ok(report) => {
            if !report.expired_meetings.is_empty()
                || !report.plan.evictions.is_empty()
                || !report.plan.warnings.is_empty()
                || !report.errors.is_empty()
            {
                print!("{}", report.render());
            }
            // One line per eviction rather than `render()` flattened: the
            // report is a page of prose, and a page of prose on one line is
            // unreadable at exactly the moment someone needs to read it.
            for ev in &report.plan.evictions {
                crate::journal::record(&format!(
                    "retention: evicted meeting {} — {} file(s), {}",
                    ev.meeting_id,
                    ev.paths.len(),
                    retention::human(ev.audio_bytes)
                ));
            }
            let summary = format!(
                "{archived} archived, {} meeting(s) expired, {} audio eviction(s), {} reclaimed, {} on disk, \
                 {} warning(s), {} error(s)",
                report.expired_meetings.len(),
                report.plan.evictions.len(),
                retention::human(report.bytes_reclaimed),
                retention::human(report.usage.audio_bytes),
                report.plan.warnings.len(),
                report.errors.len()
            );
            crate::journal::record(&format!("retention: sweep finished — {summary}"));
            summary
        }
        Err(e) => {
            diag!("  ! retention sweep failed: {e}");
            format!("sweep failed: {e}")
        }
    }
}

/// One finalized segment, as the wire sees it.
///
/// `meeting_id` is the **session** id: a live recording has no library id —
/// persist mints one only when the meeting ends — and the UI's renderer
/// appends deltas without reading the id at all. Only finals reach the
/// collector that feeds this, so `is_final` is unconditionally true.
#[must_use]
pub fn delta_from(idx: i64, seg: &fotw_stt::TranscriptSegment) -> fotw_web::Delta {
    fotw_web::Delta {
        meeting_id: seg.session_id.clone(),
        idx,
        start_ms: i64::try_from(seg.start_ms).unwrap_or(i64::MAX),
        end_ms: i64::try_from(seg.end_ms).unwrap_or(i64::MAX),
        // §7.5's "me vs them", kept on the wire: the channel is what the UI
        // styles by, and losing it here would turn it back into a
        // diarisation problem.
        channel: match seg.source {
            fotw_stt::Source::Mic => "mic".to_owned(),
            fotw_stt::Source::System => "system".to_owned(),
        },
        text: seg.text.clone(),
        is_final: true,
        utterance: None,
    }
}

/// A still-revising utterance, as the wire sees it.
///
/// `idx` is `-1` and `is_final` false: a partial is a *revision*, not a row —
/// the next one with the same channel replaces it, and only the final gets a
/// real index. Publishing these is what makes the live view move while the
/// speaker is mid-sentence instead of at utterance boundaries.
#[must_use]
pub fn delta_partial(seg: &fotw_stt::TranscriptSegment) -> fotw_web::Delta {
    fotw_web::Delta {
        idx: -1,
        is_final: false,
        // A live caption is keyed by its utterance, so several can stand
        // pending at once until the final engine's text covers each.
        utterance: (seg.provider == crate::captions::PROVIDER).then(|| seg.id.clone()),
        ..delta_from(-1, seg)
    }
}

/// Print the launch URL instead of opening a browser.
///
/// Separate from the default path because printing it puts a live credential
/// into terminal scrollback; the user asks for that explicitly.
pub fn print_launch_url(state: &fotw_web::AppState) {
    println!("{}", state.launch_url());
}

/// Ask for calendar access once, off the async runtime, and log the answer.
#[cfg(target_os = "macos")]
fn spawn_calendar_access_request() {
    let _ = std::thread::Builder::new()
        .name("fotw-calendar-access".into())
        .spawn(|| {
            let access =
                crate::calendar::eventkit::request_access(std::time::Duration::from_secs(600));
            crate::journal::record(&format!("calendar : access {}", access.label()));
        });
}

#[cfg(test)]
mod native_reentry_tests {
    use super::check_reentry_mode;
    #[test]
    fn a_native_upgrade_requires_restart_of_an_existing_dashboard_only_daemon() {
        assert!(check_reentry_mode(false, false).is_ok());
        assert!(check_reentry_mode(false, true).is_ok());
        assert!(check_reentry_mode(true, true).is_ok());
        let error = check_reentry_mode(true, false).unwrap_err();
        assert!(error.contains("dashboard remains available"));
        assert!(error.contains("Activity Monitor"));
        assert!(error.contains("fotwd"));
    }
}

#[cfg(test)]
#[test]
fn a_scheduled_sweep_skips_recovery_until_the_policy_is_readable() {
    let root = tempfile::tempdir().unwrap();
    let residue = root.path().join("sessions/checklist.retired");
    std::fs::create_dir_all(&residue).unwrap();
    let mut db = fotw_store::Db::open_in_memory(&fotw_store::DbKey::from_bytes([7; 32])).unwrap();
    db.put_setting(retention::SETTINGS_KEY, "{").unwrap();

    let status = sweep_once(&mut db, root.path());
    assert!(status.contains("sweep skipped"));
    assert!(status.contains("fotwd retention --days 90 --budget-gib 20"));
    assert!(residue.is_dir());

    retention::set_settings(&mut db, &Default::default()).unwrap();
    assert!(sweep_once(&mut db, root.path()).contains("0 error(s)"));
    assert!(!residue.exists());
}

#[cfg(test)]
#[path = "../tests/support/retention_recovery.rs"]
mod retention_recovery;

#[test]
fn a_policy_saved_during_scheduled_recovery_protects_audio() {
    let root = tempfile::tempdir().unwrap();
    let (mut db, tracks) = retention_recovery::archive_during_recovery(
        root.path(),
        r#"UPDATE settings SET value = '{"default_days":90,"budget_bytes":1073741824}' WHERE key = 'retention'"#,
    );
    retention::set_settings(&mut db, &Default::default()).unwrap();
    let status = sweep_once(&mut db, root.path());
    assert_eq!(retention::settings(&db).unwrap().default_days, 90);
    assert!(status.contains("1 archived"), "{status}");
    assert!(tracks.iter().all(|track| track.is_file()), "{status}");
}

#[test]
fn a_policy_damaged_during_scheduled_recovery_stops_the_sweep() {
    let root = tempfile::tempdir().unwrap();
    let (mut db, tracks) = retention_recovery::archive_during_recovery(
        root.path(),
        "UPDATE settings SET value = '{' WHERE key = 'retention'",
    );
    retention::set_settings(&mut db, &Default::default()).unwrap();
    let status = sweep_once(&mut db, root.path());
    assert!(
        status.contains("retention settings are damaged"),
        "{status}"
    );
    assert!(tracks.iter().all(|track| track.is_file()), "{status}");
}
