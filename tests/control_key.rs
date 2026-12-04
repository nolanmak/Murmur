use murmur::{
    control_key::ControlKey,
    core::{CompletionEffect, Dictation, RECORDING_LIMIT},
    space_hotkey::{Command, HOLD_MS, HoldSpace},
};

const FLAGS: u32 = 12;
const KEY_DOWN: u32 = 10;
const CONTROL: u64 = 1 << 18;
const CONTROL_KEY: i64 = 59;
const ESCAPE: i64 = 53;

#[derive(Clone, Copy)]
enum Event {
    Flags(u64),
    Key(i64),
    Tick,
}

use Command::{Cancel, Finish, Start};
use Event::{Flags, Key, Tick};

fn run(sequence: &[(u64, Event, Option<Command>)], busy: bool) {
    let mut control = ControlKey::default();
    let mut hold = HoldSpace::default();
    for &(time, event, expected) in sequence {
        let command = match event {
            Flags(flags) => control
                .event(FLAGS, CONTROL_KEY, flags, busy)
                .and_then(|key| hold.key(key, time).command),
            Key(code) => control
                .event(KEY_DOWN, code, 0, busy)
                .and_then(|key| hold.key(key, time).command),
            Tick => hold.tick(time).command,
        };
        assert_eq!(command, expected, "at {time} ms");
    }
}

#[test]
fn hold_threshold_and_release_are_unaffected_by_repeated_flags() {
    run(
        &[
            (0, Flags(CONTROL), None),
            (20, Flags(CONTROL), None),
            (HOLD_MS - 1, Tick, None),
            (HOLD_MS, Tick, Some(Start)),
            (HOLD_MS + 1, Flags(CONTROL), None),
            (HOLD_MS + 2, Tick, None),
            (HOLD_MS + 3, Flags(0), Some(Finish)),
            (HOLD_MS + 4, Flags(0), None),
        ],
        false,
    );
}

#[test]
fn quick_taps_shortcuts_and_busy_holds_do_not_start() {
    for event in [Flags(0), Key(0)] {
        run(
            &[
                (0, Flags(CONTROL), None),
                (50, event, None),
                (HOLD_MS, Tick, None),
            ],
            false,
        );
    }
    run(&[(0, Flags(CONTROL), None), (HOLD_MS, Tick, None)], true);
    for modifier in [1 << 17, 1 << 19, 1 << 20, 1 << 23] {
        for initial in [0, CONTROL, modifier] {
            run(
                &[
                    (0, Flags(initial), None),
                    (5, Flags(CONTROL | modifier), None),
                    (20, Flags(CONTROL), None),
                    (HOLD_MS + 5, Tick, None),
                    (HOLD_MS + 6, Flags(0), None),
                ],
                false,
            );
        }
    }
    run(&[(0, Flags(1 << 23), None), (HOLD_MS, Tick, None)], false);
}

#[test]
fn escape_cancels_pending_capture_and_finalization() {
    for prefix in [
        vec![(0, Flags(CONTROL), None)],
        vec![(0, Flags(CONTROL), None), (HOLD_MS, Tick, Some(Start))],
        vec![
            (0, Flags(CONTROL), None),
            (HOLD_MS, Tick, Some(Start)),
            (HOLD_MS + 1, Flags(0), Some(Finish)),
            (HOLD_MS + 2, Flags(CONTROL), None),
        ],
    ] {
        let mut sequence = prefix;
        sequence.extend([
            (400, Key(ESCAPE), Some(Cancel)),
            (800, Tick, None),
            (801, Flags(0), None),
        ]);
        run(&sequence, false);
    }
}

#[test]
fn macos_session_edges_preserve_ownership_and_reject_stale_completions() {
    let mut recording = Dictation::default();
    assert!(recording.start_manual());
    assert_eq!(recording.flags(true, false), None);
    assert_eq!(recording.flags(false, false), None);
    assert!(recording.cancel());

    for timed_out in [false, true] {
        assert_eq!(recording.flags(true, false), Some("start"));
        let old = recording.generation();
        // Release can arrive before the native microphone has opened.
        if timed_out {
            let before_limit = RECORDING_LIMIT - std::time::Duration::from_millis(1);
            assert!(!recording.stop_if_overdue(before_limit));
            assert!(recording.stop_if_overdue(RECORDING_LIMIT));
            assert!(!recording.stop_if_overdue(RECORDING_LIMIT));
        } else {
            assert_eq!(recording.flags(false, false), Some("finish"));
        }
        assert_eq!(recording.flags(false, false), None);
        assert!(recording.cancel());
        assert_eq!(recording.flags(true, false), Some("start"));
        assert_eq!(recording.flags(false, false), Some("finish"));
        assert_eq!(recording.complete(old, Ok("stale".into())), None);
        assert_eq!(
            recording.complete(recording.generation(), Ok("current".into())),
            Some(CompletionEffect::Transcript("current".into()))
        );
    }
}
