use murmur::{control_key::ControlKey, space_hotkey::Key};

const FLAGS_CHANGED: u32 = 12;
const KEY_DOWN: u32 = 10;
const CONTROL: u64 = 1 << 18;
const SHIFT: u64 = 1 << 17;
const OPTION: u64 = 1 << 19;
const COMMAND: u64 = 1 << 20;
const LEFT_CONTROL: i64 = 59;
const LEFT_OPTION: i64 = 58;
const RIGHT_OPTION: i64 = 61;

fn key(k: Option<Key>) -> &'static str {
    match k {
        Some(Key::Down) => "down",
        Some(Key::Up) => "up",
        Some(Key::Other) => "other",
        Some(Key::ModifiedDown) => "modified",
        Some(Key::Escape) => "escape",
        Some(Key::Repeat) => "repeat",
        None => "none",
    }
}

#[test]
fn plain_control_is_unchanged_dictation() {
    let mut c = ControlKey::default();
    assert_eq!(
        key(c.event(FLAGS_CHANGED, LEFT_CONTROL, CONTROL, false)),
        "down"
    );
    assert_eq!(key(c.event(KEY_DOWN, 0, CONTROL, false)), "other");
    assert_eq!(key(c.event(KEY_DOWN, 53, CONTROL, false)), "escape");
    assert_eq!(key(c.event(FLAGS_CHANGED, LEFT_CONTROL, 0, false)), "up");
    // Keys while Control is up are not ours.
    assert_eq!(key(c.event(KEY_DOWN, 0, 0, false)), "none");
}

#[test]
fn control_with_shift_command_or_while_busy_passes_through() {
    let mut c = ControlKey::default();
    assert_eq!(
        key(c.event(FLAGS_CHANGED, LEFT_CONTROL, CONTROL | SHIFT, false)),
        "modified"
    );
    c.event(FLAGS_CHANGED, LEFT_CONTROL, 0, false);
    assert_eq!(
        key(c.event(FLAGS_CHANGED, LEFT_CONTROL, CONTROL | COMMAND, false)),
        "modified"
    );
    c.event(FLAGS_CHANGED, LEFT_CONTROL, 0, false);
    assert_eq!(
        key(c.event(FLAGS_CHANGED, LEFT_CONTROL, CONTROL, true)),
        "modified"
    );
    c.event(FLAGS_CHANGED, LEFT_CONTROL, 0, false);
    // Shift joining a held Control is a shortcut.
    c.event(FLAGS_CHANGED, LEFT_CONTROL, CONTROL, false);
    assert_eq!(
        key(c.event(FLAGS_CHANGED, 56, CONTROL | SHIFT, false)),
        "other"
    );
}

#[test]
fn shift_command_and_fn_make_control_a_shortcut_in_either_order() {
    for (code, modifier) in [(56, SHIFT), (55, COMMAND), (63, 1 << 23)] {
        let mut c = ControlKey::default();
        assert_eq!(key(c.event(FLAGS_CHANGED, code, modifier, false)), "none");
        assert_eq!(
            key(c.event(FLAGS_CHANGED, LEFT_CONTROL, CONTROL | modifier, false)),
            "modified"
        );
        assert_eq!(key(c.event(FLAGS_CHANGED, code, CONTROL, false)), "none");
        c.event(FLAGS_CHANGED, LEFT_CONTROL, 0, false);
        c.event(FLAGS_CHANGED, LEFT_CONTROL, CONTROL, false);
        assert_eq!(
            key(c.event(FLAGS_CHANGED, code, CONTROL | modifier, false)),
            "other"
        );
    }
}

#[test]
fn control_with_option_held_first_is_a_speak_dictation() {
    let mut c = ControlKey::default();
    assert_eq!(
        key(c.event(FLAGS_CHANGED, LEFT_CONTROL, CONTROL | OPTION, false)),
        "down"
    );
    assert!(c.speak());
    assert_eq!(
        key(c.event(FLAGS_CHANGED, LEFT_CONTROL, OPTION, false)),
        "up"
    );
    assert!(
        c.speak(),
        "speak stays set for the dictation that just ended"
    );
    // The next plain Control hold is ordinary dictation again.
    c.event(FLAGS_CHANGED, LEFT_CONTROL, CONTROL, false);
    assert!(!c.speak());
}

#[test]
fn option_joining_a_held_control_makes_it_a_speak_dictation() {
    for option in [LEFT_OPTION, RIGHT_OPTION] {
        let mut c = ControlKey::default();
        c.event(FLAGS_CHANGED, LEFT_CONTROL, CONTROL, false);
        assert_eq!(
            key(c.event(FLAGS_CHANGED, option, CONTROL | OPTION, false)),
            "none"
        );
        assert!(c.speak());
        // Releasing Option first keeps it a speak dictation.
        assert_eq!(key(c.event(FLAGS_CHANGED, option, CONTROL, false)), "none");
        assert!(c.speak());
        assert_eq!(key(c.event(FLAGS_CHANGED, LEFT_CONTROL, 0, false)), "up");
    }
}

#[test]
fn control_option_with_a_key_is_still_a_shortcut() {
    // VoiceOver and app shortcuts (Control+Option+key) stay shortcuts.
    let mut c = ControlKey::default();
    c.event(FLAGS_CHANGED, LEFT_CONTROL, CONTROL | OPTION, false);
    assert_eq!(key(c.event(KEY_DOWN, 4, CONTROL | OPTION, false)), "other");
}

#[test]
fn control_session_sequences() {
    use murmur::{core::Dictation, space_hotkey::Command::*};
    #[derive(Clone, Copy)]
    enum Event {
        Down,
        Up,
        Tick,
        Esc,
        ShiftDown,
        OptionDown,
        Timeout,
        ResultFor(u64),
    }
    use Event::*;
    type Case = (
        &'static str,
        &'static [(u64, Event)],
        &'static [(u64, &'static str)],
    );
    let cases: &[Case] = &[
        ("tap", &[(0, Down), (349, Up), (350, Tick)], &[]),
        (
            "repeat and release during startup",
            &[
                (0, Down),
                (200, Down),
                (349, Tick),
                (350, Tick),
                (351, Down),
                (352, Tick),
                (353, Up),
                (354, Up),
                (355, ResultFor(1)),
            ],
            &[(350, "start"), (353, "finish"), (355, "insert")],
        ),
        (
            "release before timer",
            &[(0, Down), (350, Up), (351, Tick)],
            &[(350, "start"), (350, "finish")],
        ),
        (
            "shift rollover",
            &[(0, Down), (200, ShiftDown), (350, Tick), (400, Up)],
            &[],
        ),
        (
            "answer aloud",
            &[
                (0, Down),
                (200, OptionDown),
                (350, Tick),
                (400, Up),
                (401, ResultFor(1)),
            ],
            &[(350, "start"), (400, "finish"), (401, "insert")],
        ),
        (
            "escape pending",
            &[(0, Down), (100, Esc), (350, Tick), (400, Up)],
            &[],
        ),
        (
            "escape during startup",
            &[
                (0, Down),
                (350, Tick),
                (351, Esc),
                (352, Up),
                (353, ResultFor(1)),
            ],
            &[(350, "start"), (351, "cancel")],
        ),
        (
            "shortcut while recording",
            &[
                (0, Down),
                (350, Tick),
                (400, ShiftDown),
                (401, Up),
                (402, ResultFor(1)),
            ],
            &[(350, "start"), (400, "cancel")],
        ),
        (
            "escape while finishing",
            &[
                (0, Down),
                (350, Tick),
                (400, Up),
                (401, Esc),
                (402, ResultFor(1)),
            ],
            &[(350, "start"), (400, "finish"), (401, "cancel")],
        ),
        (
            "busy hold outlasts result",
            &[
                (0, Down),
                (350, Tick),
                (400, Up),
                (401, Down),
                (402, ResultFor(1)),
                (800, Tick),
                (810, Up),
            ],
            &[(350, "start"), (400, "finish"), (402, "insert")],
        ),
        (
            "busy hold and late result",
            &[
                (0, Down),
                (350, Tick),
                (400, Up),
                (401, Down),
                (402, Esc),
                (800, Tick),
                (810, Up),
                (900, Down),
                (1250, Tick),
                (1300, Up),
                (1301, ResultFor(1)),
                (1302, ResultFor(3)),
            ],
            &[
                (350, "start"),
                (400, "finish"),
                (402, "cancel"),
                (1250, "start"),
                (1300, "finish"),
                (1302, "insert"),
            ],
        ),
        (
            "limit",
            &[
                (0, Down),
                (350, Tick),
                (120349, Timeout),
                (120350, Timeout),
                (120351, Timeout),
                (120352, Up),
                (120353, ResultFor(1)),
            ],
            &[(350, "start"), (120350, "finish"), (120353, "insert")],
        ),
    ];
    for &(name, events, expected) in cases {
        let mut control = ControlKey::default();
        let mut started = 0;
        let mut session = Dictation::default();
        let mut effects = vec![];
        for &(now, event) in events {
            let (kind, code, flags) = match event {
                Down => (FLAGS_CHANGED, LEFT_CONTROL, CONTROL),
                Up => (FLAGS_CHANGED, LEFT_CONTROL, 0),
                Esc => (KEY_DOWN, 53, 0),
                ShiftDown => (FLAGS_CHANGED, 56, CONTROL | SHIFT),
                OptionDown => (FLAGS_CHANGED, LEFT_OPTION, CONTROL | OPTION),
                Tick => (0, 0, 0),
                Timeout => {
                    if session.stop_if_due(std::time::Duration::from_millis(now - started)) {
                        control.suspend();
                        effects.push((now, "finish"));
                    }
                    continue;
                }
                ResultFor(id) => {
                    if let Some(murmur::core::CompletionEffect::Transcript(_)) =
                        session.complete(id, Ok("text".into()))
                    {
                        assert_eq!(id, session.generation(), "{name}");
                        effects.push((now, "insert"));
                    }
                    continue;
                }
            };
            let busy = session.phase != murmur::core::Phase::Idle;
            let mut apply = |command| match command {
                Start if session.start_manual() => {
                    started = now;
                    effects.push((now, "start"));
                }
                Finish if session.stop() => effects.push((now, "finish")),
                Cancel if session.cancel() => effects.push((now, "cancel")),
                _ => {}
            };
            if matches!(event, Tick) {
                if let Some(command) = control.tick(now) {
                    apply(command);
                }
            } else if let Some(key) = control.event(kind, code, flags, busy) {
                control.handle(key, now, apply);
            }
        }
        assert_eq!(effects, expected, "{name}");
    }
}
