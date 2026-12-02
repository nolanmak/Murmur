use murmur::{capture::MicrophoneState, core::Phase, indicator::desktop_activity};

#[test]
fn recording_requires_both_capture_ownership_and_frames() {
    use MicrophoneState::*;
    for state in [Idle, Preparing, Starting, Stopping, CleaningUp] {
        assert_eq!(
            desktop_activity(Phase::Recording, state, true),
            "Starting microphone…"
        );
    }
    assert_eq!(
        desktop_activity(Phase::Recording, Capturing, false),
        "Starting microphone…"
    );
    assert_eq!(
        desktop_activity(Phase::Recording, Capturing, true),
        "Recording"
    );
    assert_eq!(
        desktop_activity(Phase::Processing, Capturing, true),
        "Processing…"
    );
    assert_eq!(desktop_activity(Phase::Idle, Capturing, true), "Idle");
}
