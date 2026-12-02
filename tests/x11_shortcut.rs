use murmur::platform::x11_shortcut::{Controls, Event, Shortcut};
use murmur::space_hotkey::{Command::*, HOLD_MS};

#[test]
fn threshold_overlap_repeat_and_quick_tap() {
    for (first, second) in [
        (Controls::LEFT, Controls::RIGHT),
        (Controls::RIGHT, Controls::LEFT),
    ] {
        let mut keys = Shortcut::default();
        assert_eq!(keys.event(Event::Press(first), 0, false), None);
        assert_eq!(keys.event(Event::Release(first), HOLD_MS - 1, false), None);
        assert_eq!(keys.tick(HOLD_MS, false), None);
        assert_eq!(keys.event(Event::Press(first), 1000, false), None);
        assert_eq!(keys.event(Event::Press(first), 1100, false), None);
        assert_eq!(keys.event(Event::Press(second), 1200, false), None);
        assert_eq!(keys.tick(1000 + HOLD_MS - 1, false), None);
        assert_eq!(keys.tick(1000 + HOLD_MS, false), Some(Start));
        assert_eq!(keys.tick(1500, true), None);
        assert_eq!(keys.event(Event::Release(first), 1600, true), None);
        assert_eq!(keys.event(Event::Release(second), 1700, true), Some(Finish));
        assert_eq!(keys.event(Event::Release(second), 1800, true), None);
    }
}

#[test]
fn chords_and_escape_cancel_until_all_controls_are_up() {
    for interrupt in [Event::Chord, Event::Escape] {
        for active in [false, true] {
            let mut keys = Shortcut::default();
            keys.event(Event::Press(Controls::LEFT), 0, false);
            if active {
                assert_eq!(keys.tick(HOLD_MS, false), Some(Start));
            }
            assert_eq!(
                keys.event(interrupt, HOLD_MS, active),
                active.then_some(Cancel)
            );
            assert_eq!(keys.event(Event::Press(Controls::RIGHT), 400, false), None);
            assert_eq!(keys.tick(900, false), None);
            assert_eq!(keys.event(Event::Release(Controls::LEFT), 910, false), None);
            assert_eq!(
                keys.event(Event::Release(Controls::RIGHT), 920, false),
                None
            );
            keys.event(Event::Press(Controls::RIGHT), 1000, false);
            assert_eq!(keys.tick(1000 + HOLD_MS, false), Some(Start));
        }
    }
}

#[test]
fn busy_or_preexisting_chords_cannot_arm_a_hold() {
    for (event, busy) in [
        (Event::ModifiedPress(Controls::LEFT), false),
        (Event::Press(Controls::LEFT), true),
    ] {
        let mut keys = Shortcut::default();
        keys.event(event, 0, busy);
        assert_eq!(keys.tick(HOLD_MS, false), None);
        keys.event(Event::Release(Controls::LEFT), 500, false);
        keys.event(Event::Press(Controls::RIGHT), 600, false);
        assert_eq!(keys.tick(600 + HOLD_MS, true), None);
        assert_eq!(keys.tick(1200, false), None);
    }
}

#[test]
fn lost_release_focus_and_shutdown_cancel_once_and_rearm_on_fresh_press() {
    for physical in [Controls::NONE, Controls::RIGHT, Controls::LEFT] {
        let mut keys = Shortcut::default();
        keys.event(Event::Press(Controls::LEFT), 0, false);
        assert_eq!(keys.tick(HOLD_MS, false), Some(Start));
        assert_eq!(keys.reset(physical), Some(Cancel));
        assert_eq!(keys.reset(physical), None);
        assert_eq!(keys.tick(900, false), None);
        keys.event(Event::Release(Controls::LEFT), 910, false);
        keys.event(Event::Release(Controls::RIGHT), 920, false);
        keys.event(Event::Press(Controls::LEFT), 1000, false);
        assert_eq!(keys.tick(1000 + HOLD_MS, false), Some(Start));
    }
    let mut keys = Shortcut::default();
    keys.event(Event::Press(Controls::LEFT), 0, false);
    assert_eq!(keys.reset(Controls::LEFT), None);
    assert_eq!(keys.tick(HOLD_MS, false), None);
    assert_eq!(keys.event(Event::Escape, 500, true), Some(Cancel));
}

#[test]
fn escape_during_processing_rejects_late_completion() {
    use murmur::core::Dictation;
    let mut keys = Shortcut::default();
    let mut dictation = Dictation::default();
    keys.event(Event::Press(Controls::LEFT), 0, false);
    assert_eq!(keys.tick(HOLD_MS, false), Some(Start));
    assert!(dictation.start_manual());
    let attempt = dictation.generation();

    assert_eq!(
        keys.event(Event::Release(Controls::LEFT), 500, true),
        Some(Finish)
    );
    assert!(dictation.stop());
    assert_eq!(keys.event(Event::Escape, 510, true), Some(Cancel));
    assert!(dictation.cancel());
    assert_eq!(
        dictation.complete(attempt, Ok("Fixture café 42.".into())),
        None
    );
    assert!(dictation.start_manual());
}

#[test]
fn manually_replaced_recording_is_unaffected_by_old_control_release() {
    let mut keys = Shortcut::default();
    keys.event(Event::Press(Controls::LEFT), 0, false);
    keys.event(Event::Press(Controls::RIGHT), 100, false);
    assert_eq!(keys.tick(HOLD_MS, false), Some(Start));
    keys.disarm(keys.controls());

    assert_eq!(keys.event(Event::Release(Controls::LEFT), 500, true), None);
    assert_eq!(keys.event(Event::Release(Controls::RIGHT), 520, true), None);
    assert_eq!(keys.event(Event::Press(Controls::LEFT), 600, false), None);
    assert_eq!(keys.tick(600 + HOLD_MS, false), Some(Start));
}
