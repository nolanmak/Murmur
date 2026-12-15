use murmur::{
    space_hotkey::{Command, HOLD_MS},
    x11_shortcut::Shortcut,
};

#[test]
fn threshold_and_overlap_start_and_finish_once() {
    for (first, second) in [(1, 2), (2, 1)] {
        let mut shortcut = Shortcut::default();
        assert_eq!(shortcut.controls(first, false, 0), None);
        assert_eq!(shortcut.sample(first, HOLD_MS - 1), None);
        assert_eq!(shortcut.controls(first, false, HOLD_MS - 1), None);
        assert_eq!(shortcut.controls(3, false, HOLD_MS - 1), None);
        assert_eq!(shortcut.sample(3, HOLD_MS), Some(Command::Start));
        assert_eq!(shortcut.sample(3, HOLD_MS + 1), None);
        assert_eq!(shortcut.controls(second, false, HOLD_MS + 2), None);
        assert_eq!(
            shortcut.controls(0, false, HOLD_MS + 3),
            Some(Command::Finish)
        );
        assert_eq!(shortcut.controls(0, false, HOLD_MS + 4), None);
    }
}

#[test]
fn quick_taps_and_chords_before_hold_do_not_record() {
    let mut shortcut = Shortcut::default();
    shortcut.controls(1, false, 0);
    assert_eq!(shortcut.controls(0, false, HOLD_MS - 1), None);
    assert_eq!(shortcut.sample(0, HOLD_MS), None);
    shortcut.controls(2, false, 400);
    assert_eq!(shortcut.other(false, 401), None);
    assert_eq!(shortcut.sample(2, 400 + HOLD_MS), None);
    assert_eq!(shortcut.controls(0, false, 800), None);
    shortcut.controls(1, true, 900);
    assert_eq!(shortcut.sample(1, 900 + HOLD_MS), None);
}

#[test]
fn chords_and_escape_after_hold_cancel_without_finishing() {
    for escape in [false, true] {
        let mut shortcut = Shortcut::default();
        shortcut.controls(1, false, 0);
        assert_eq!(shortcut.sample(1, HOLD_MS), Some(Command::Start));
        assert_eq!(shortcut.other(escape, HOLD_MS + 1), Some(Command::Cancel));
        assert_eq!(shortcut.other(escape, HOLD_MS + 2), None);
        assert_eq!(shortcut.controls(0, false, HOLD_MS + 3), None);
    }
}

#[test]
fn lost_release_or_session_requires_a_clean_new_hold() {
    for physical in [0, 1] {
        let mut shortcut = Shortcut::default();
        shortcut.controls(1, false, 0);
        assert_eq!(shortcut.sample(1, HOLD_MS), Some(Command::Start));
        let effect = if physical == 0 {
            shortcut.sample(0, 400)
        } else {
            shortcut.invalidate(1)
        };
        assert_eq!(effect, Some(Command::Cancel));
        assert_eq!(shortcut.sample(physical, 800), None);
        assert_eq!(shortcut.controls(0, false, 801), None);
        shortcut.controls(2, false, 900);
        assert_eq!(shortcut.sample(2, 900 + HOLD_MS), Some(Command::Start));
    }
}

#[test]
fn escape_and_invalidation_can_cancel_processing() {
    for escape in [false, true] {
        let mut shortcut = Shortcut::default();
        shortcut.controls(1, false, 0);
        assert_eq!(shortcut.sample(1, HOLD_MS), Some(Command::Start));
        assert_eq!(shortcut.controls(0, false, 400), Some(Command::Finish));
        let effect = if escape {
            shortcut.other(true, 401)
        } else {
            shortcut.invalidate(0)
        };
        assert_eq!(effect, Some(Command::Cancel));
        assert_eq!(shortcut.other(true, 402), None);
    }
}
