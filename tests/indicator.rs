use murmur::core::Phase;
use murmur::indicator::*;
#[test]
fn shell_messages_map_to_success_cancel_or_notice() {
    for m in ["Text inserted", "Transcript copied"] {
        assert_eq!(classify(m), Kind::Success, "{m}");
    }
    for m in [
        "Cancelled",
        "Cancelled Control shortcut",
        "Remote copy cancelled",
    ] {
        assert_eq!(classify(m), Kind::Cancelled, "{m}");
    }
    for m in [
        "Cancelled before microphone startup",
        "No speech detected",
        "Transcript ready — choose Copy Last Transcript",
        "Insertion blocked: focus changed or field unsupported. Use Copy Last Transcript.",
        "Input queue overflow; dictation cancelled",
        "Choose a supported text field. Password fields are blocked.",
        "Use Set up permissions in the Control menu, then try again.",
        "Enable Accessibility. Keep Wispr Flow on Fn; hold Control here.",
        "Microphone stopped delivering audio; no text inserted",
        "Remote mode: use Start/Stop in menu",
        "Transcript ready · Review for RustDesk…",
        "Copied · paste manually in RustDesk",
        "Restore failed; recovery retained for retry",
    ] {
        assert_eq!(classify(m), Kind::Notice, "{m}");
    }
}
#[test]
fn idle_pill_is_far_smaller_than_active_looks() {
    let (w, h) = Look::Idle.size(0.0);
    assert!(w <= 40.0 && h <= 8.0);
    let (warning_width, warning_height) = Look::Warning.size(180.0);
    assert!(warning_width >= 180.0 && warning_height > h);
    for look in [Look::Armed, Look::Success] {
        let (aw, ah) = look.size(0.0);
        assert!(aw > w && ah > h && aw <= 48.0 && ah <= 8.0, "{look:?}");
    }
    for look in [
        Look::Starting,
        Look::Listening,
        Look::Processing,
        Look::Notice,
    ] {
        let (aw, ah) = look.size(80.0);
        assert!(aw * ah >= 4.0 * w * h, "{look:?}");
    }
    assert_eq!(Look::Notice.size(1000.0).0, NOTICE_MAX_WIDTH);
    assert_eq!(Look::Notice.size(40.5), (65.0, NOTICE_HEIGHT));
}
#[test]
fn listening_bars_stay_in_bounds_and_move() {
    for i in 0..BARS {
        let heights: Vec<f64> = (0..200).map(|t| bar_height(i, t * 20)).collect();
        assert!(heights.iter().all(|h| (BAR_MIN..=BAR_MAX).contains(h)));
        let (lo, hi) = heights
            .iter()
            .fold((f64::MAX, f64::MIN), |(lo, hi), h| (lo.min(*h), hi.max(*h)));
        assert!(hi - lo > 4.0, "bar {i} barely moves");
    }
    assert_ne!(bar_height(0, 500), bar_height(1, 500));
    // Half-point steps land on device pixels at 2x.
    assert!((0..500).all(|t| (bar_height(3, t) * 2.0).fract() == 0.0));
}
#[test]
fn dots_pulse_within_visible_range() {
    for i in 0..DOTS {
        for t in (0..3000).step_by(20) {
            assert!((0.3..=1.0).contains(&dot_alpha(i, t)));
            assert!(dot_lift(i, t).abs() <= 1.5);
        }
    }
    assert_ne!(dot_alpha(0, 100), dot_alpha(2, 100));
}
#[test]
fn easing_converges_and_snaps_without_overshoot() {
    for (from, to) in [(36.0, 64.0), (300.0, 36.0), (6.0, 22.0)] {
        let mut size = from;
        let mut ticks = 0;
        while size != to {
            let next = ease(size, to);
            assert!((next - to).abs() < (size - to).abs());
            assert!((from..=to).contains(&next) || (to..=from).contains(&next));
            size = next;
            ticks += 1;
            assert!(ticks < 20, "did not settle");
        }
    }
    assert_eq!(ease(22.0, 22.0), 22.0);
}
#[test]
fn armed_hint_waits_for_a_hold_and_expires_unless_dictation_starts() {
    let mut ind = Indicator::default();
    ind.arm(1000);
    assert_eq!(ind.look(1000, Phase::Idle, false, false), Look::Idle);
    assert_eq!(
        ind.look(1000 + ARMED_DELAY_MS, Phase::Idle, false, false),
        Look::Armed
    );
    assert_eq!(
        ind.look(1000 + ARMED_MS - 1, Phase::Idle, false, true),
        Look::Armed
    );
    assert_eq!(
        ind.look(1000 + ARMED_MS, Phase::Idle, false, false),
        Look::Idle
    );
    assert_eq!(
        ind.look(1000 + ARMED_MS, Phase::Idle, false, true),
        Look::Warning
    );
    assert_eq!(
        ind.look(1100, Phase::Recording, false, false),
        Look::Starting
    );
    ind.arm(5000);
    ind.disarm();
    assert_eq!(
        ind.look(5000 + ARMED_DELAY_MS, Phase::Idle, false, false),
        Look::Idle
    );
}
#[test]
fn session_phases_and_flashes_choose_the_look() {
    let mut ind = Indicator::default();
    assert_eq!(ind.look(0, Phase::Recording, true, false), Look::Listening);
    assert_eq!(
        ind.look(0, Phase::Processing, true, false),
        Look::Processing
    );
    assert_eq!(ind.message("Text inserted", 100), None);
    assert_eq!(ind.look(100, Phase::Idle, false, true), Look::Success);
    assert_eq!(
        ind.look(100 + SUCCESS_MS, Phase::Idle, false, false),
        Look::Idle
    );
    assert_eq!(
        ind.message("No speech detected", 2000).as_deref(),
        Some("No speech detected")
    );
    assert_eq!(ind.look(2000, Phase::Recording, true, false), Look::Notice);
    assert_eq!(
        ind.look(2000 + NOTICE_MS, Phase::Recording, true, false),
        Look::Listening
    );
    ind.message("No speech detected", 3000);
    assert_eq!(ind.message("Cancelled", 3100), None);
    assert_eq!(ind.look(3100, Phase::Idle, false, false), Look::Idle);
    ind.message("No speech detected", 4000);
    ind.clear();
    assert_eq!(
        ind.look(4000, Phase::Recording, false, false),
        Look::Starting
    );
}
#[test]
fn notice_text_fits_whole_or_falls_back_to_the_first_clause() {
    for m in [
        "Finalization timed out; no text inserted",
        "Input queue overflow; dictation cancelled",
        "Remote mode: use Start/Stop in menu",
        "Transcript ready · Review for RustDesk…",
    ] {
        assert_eq!(shorten(m), m);
    }
    assert_eq!(
        shorten("Choose a supported text field. Password fields are blocked."),
        "Choose a supported text field"
    );
    assert_eq!(
        shorten("Record a single-line transcript first; remote copy rejects control characters"),
        "Record a single-line transcript first"
    );
    let long = "Deepgram rejected the streaming session because the configured credential expired";
    let short = shorten(long);
    assert!(short.ends_with('…') && long.starts_with(short.trim_end_matches('…')));
    for m in [
        long,
        "x".repeat(200).as_str(),
        "",
        "Unicode — ✓ ünïcödé ".repeat(9).as_str(),
        "Audio buffer overflow or microphone failure; no text inserted",
        "Provider disconnected before finalization; no text inserted",
    ] {
        assert!(shorten(m).chars().count() <= NOTICE_CHARS, "{m}");
    }
}
#[test]
fn notices_keep_the_recovery_hint() {
    assert_eq!(
        shorten("Insertion blocked: focus changed or field unsupported. Use Copy Last Transcript."),
        "Insertion blocked · Copy Last Transcript"
    );
    assert_eq!(
        shorten("Transcript ready — choose Copy Last Transcript"),
        "Transcript ready — choose Copy Last Transcript"
    );
    assert_eq!(
        shorten("Cannot preserve clipboard; use Copy Last Transcript"),
        "Cannot preserve clipboard · Copy Last Transcript"
    );
    assert_eq!(
        shorten("Copy failed or clipboard changed; use Restore previous clipboard if available"),
        "Copy failed · Restore previous clipboard"
    );
    for m in [
        "Cannot preserve clipboard; use Copy Last Transcript",
        "Use Copy Last Transcript (clipboard has multiple items)",
        "Deepgram took far too long to answer the finalize request. Use Copy Last Transcript.",
    ] {
        let short = shorten(m);
        assert!(short.contains("Copy Last Transcript"), "{m} -> {short}");
        assert!(short.chars().count() <= NOTICE_CHARS, "{short}");
    }
}

#[test]
fn local_delivery_notice_expires_while_permission_warning_remains_independent() {
    use murmur::{
        core::Phase,
        indicator::{Indicator, Look, NOTICE_MS},
        local_delivery::Failure,
    };
    let mut indicator = Indicator::default();
    let message = Failure::UnsupportedClipboard.recovery_message(false);
    let notice = indicator.message(message, 100).unwrap();
    assert!(notice.starts_with("Transcript ready"));
    assert!(notice.contains("Copy Last Transcript"));
    assert_eq!(indicator.look(100, Phase::Idle, false, false), Look::Notice);
    assert_eq!(
        indicator.look(100 + NOTICE_MS, Phase::Idle, false, false),
        Look::Idle
    );
    assert_eq!(
        indicator.look(100 + NOTICE_MS, Phase::Idle, false, true),
        Look::Warning
    );
}

#[test]
fn pending_native_cleanup_stays_visible_after_cancel_and_notice_expiry() {
    use murmur::capture::MicrophoneState as Mic;
    let mut indicator = Indicator::default();
    indicator.message("Cancelled", 0);
    for state in [
        Mic::Preparing,
        Mic::Starting,
        Mic::Capturing,
        Mic::Stopping,
        Mic::CleaningUp,
        Mic::CleanupFailed,
        Mic::Unconfirmed,
    ] {
        assert_eq!(
            indicator.look_with_microphone(100_000, Phase::Idle, false, false, state),
            Look::Notice,
            "{state:?} cannot look idle while native ownership is unresolved"
        );
        assert!(microphone_notice(state, Phase::Idle).is_some());
    }
    assert_eq!(
        indicator.look_with_microphone(100_001, Phase::Idle, false, false, Mic::Idle),
        Look::Idle
    );
    assert_eq!(microphone_notice(Mic::Idle, Phase::Idle), None);
}
#[test]
fn stopped_cleanup_and_unconfirmed_stop_have_distinct_honest_labels() {
    use murmur::capture::MicrophoneState as Mic;
    assert!(
        microphone_notice(Mic::Stopping, Phase::Idle)
            .unwrap()
            .contains("may still be recording")
    );
    assert!(
        microphone_notice(Mic::CleaningUp, Phase::Idle)
            .unwrap()
            .contains("stopped")
    );
    assert!(
        microphone_notice(Mic::Unconfirmed, Phase::Idle)
            .unwrap()
            .contains("click to restart Murmur")
    );
    assert_eq!(microphone_notice(Mic::Capturing, Phase::Recording), None);
    assert_eq!(microphone_notice(Mic::Preparing, Phase::Recording), None);
    assert_eq!(
        Indicator::default().look_with_microphone(0, Phase::Recording, true, false, Mic::Capturing),
        Look::Listening
    );
}

#[test]
fn unconfirmed_cleanup_pill_keeps_the_restart_action_visible() {
    let message =
        microphone_notice(murmur::capture::MicrophoneState::Unconfirmed, Phase::Idle).unwrap();
    let pill = shorten(message);
    assert!(
        pill.contains("click to restart Murmur"),
        "the persistent pill needs an actionable recovery: {pill}"
    );
    assert!(pill.contains("may be recording"));
    assert!(pill.chars().count() <= NOTICE_CHARS);
}

#[test]
fn confirmed_stop_survives_cleanup_failure_in_the_persistent_ui() {
    let state = murmur::capture::MicrophoneState::CleanupFailed;
    let notice = microphone_notice(state, Phase::Idle).unwrap();
    assert!(notice.contains("stopped") && notice.contains("click to restart Murmur"));
    assert!(!notice.contains("may be recording") && !notice.contains("may still be recording"));
    assert_eq!(
        Indicator::default().look_with_microphone(100_000, Phase::Idle, false, false, state),
        Look::Notice
    );
}

#[test]
fn streaming_partials_show_their_latest_words_truncated_while_recording() {
    // #100: the pill shows what the streaming engine hears, newest words last.
    let long = "the quick brown fox jumps over the lazy dog and then keeps on running far away";
    let shown = live_text(long);
    assert!(shown.chars().count() <= NOTICE_CHARS, "{shown}");
    assert!(
        shown.starts_with('…') && shown.ends_with("far away"),
        "{shown}"
    );
    assert!(!shown[3..].starts_with(' '), "cut at a word: {shown}");
    assert_eq!(live_text("  hello world "), "hello world");
    let indicator = Indicator::default();
    assert_eq!(
        indicator.look_live(0, Phase::Recording, true, false),
        Look::Live
    );
    // Only while recording; once released the usual processing look returns.
    assert_eq!(
        indicator.look_live(0, Phase::Processing, true, false),
        Look::Processing
    );
    assert_eq!(
        Look::Live.size(120.0).1,
        Look::Notice.size(120.0).1,
        "a text pill"
    );
}

#[test]
fn the_live_pill_keeps_one_width_so_partials_do_not_reflow_it() {
    // #100 review: a new partial every ~0.56 s must not resize the pill,
    // or it eases to the new width and hides its text each time.
    assert_eq!(Look::Live.size(40.0), Look::Live.size(260.0));
    assert_eq!(Look::Live.size(40.0), (NOTICE_MAX_WIDTH, NOTICE_HEIGHT));
}

#[test]
fn cancel_clears_the_armed_hint_and_reveals_the_permission_warning() {
    let mut indicator = Indicator::default();
    indicator.arm(0);
    assert_eq!(
        indicator.look(ARMED_DELAY_MS, Phase::Idle, false, false),
        Look::Armed
    );
    indicator.message("Cancelled", ARMED_DELAY_MS);
    assert_eq!(
        indicator.look(ARMED_DELAY_MS, Phase::Idle, false, true),
        Look::Warning
    );
}

#[test]
fn active_pill_keeps_activity_readable_with_or_without_a_streaming_preview() {
    assert_eq!(
        Look::Starting.activity_label(),
        Some("Starting microphone…")
    );
    assert_eq!(Look::Listening.activity_label(), Some("Recording"));
    assert_eq!(Look::Processing.activity_label(), Some("Finishing"));
    assert_eq!(Look::Notice.activity_label(), None);
    assert_eq!(recording_preview("  "), "Recording");
    assert_eq!(recording_preview(" two   words "), "Recording · two words");
    let preview = recording_preview("The quick brown fox jumps over the lazy dog and runs away");
    assert!(preview.starts_with("Recording · …"));
    assert!(preview.ends_with("runs away"));
    assert!(preview.chars().count() <= NOTICE_CHARS);
}
