//! Switching engines with a chord: only ready engines are offered, nothing is
//! applied until the notice goes away, and no press can start a dictation.
use murmur::engine_hotkey::{
    Availability, COMMIT_MS, Chord, Press, Switcher, check_local, menu_label, model_installed, tag,
};
use murmur::speech::{LocalEngine, Provider, Settings};

fn ok() -> Option<Result<(), String>> {
    Some(Ok(()))
}
fn no(reason: &str) -> Option<Result<(), String>> {
    Some(Err(reason.into()))
}
fn all_ready() -> Availability {
    Availability {
        cloud: ok(),
        parakeet: ok(),
        streaming: ok(),
        whisper: ok(),
    }
}
/// Press the chord with nothing on screen and answer the look it asks for.
fn first_press(
    s: &mut Switcher,
    current: &Provider,
    ready: &Availability,
    offline: bool,
    now: u64,
) -> Press {
    assert_eq!(s.press(Some(current), ready, offline, now), Press::Check);
    s.checked(Some(current), ready, offline, now).unwrap()
}

#[test]
fn the_chord_never_opens_the_microphone() {
    use murmur::{control_key::ControlKey, space_hotkey::HoldSpace};
    const FLAGS_CHANGED: u32 = 12;
    const KEY_DOWN: u32 = 10;
    const SHIFT: u64 = 1 << 17;
    const OPTION: u64 = 1 << 19;
    let chord = Chord::default();
    assert_eq!(chord.key_code(), 46, "M");
    assert!(chord.option && chord.shift && !chord.command);
    let m = i64::from(chord.key_code());
    // The keyboard events of the chord, held for ten seconds, as the
    // dictation key's own state machine sees them.
    let (mut control, mut hold) = (ControlKey::default(), HoldSpace::default());
    let mut now = 0;
    for (kind, code, flags) in [
        (FLAGS_CHANGED, 58, OPTION),
        (FLAGS_CHANGED, 56, OPTION | SHIFT),
        (KEY_DOWN, m, OPTION | SHIFT),
        (KEY_DOWN, m, OPTION | SHIFT),
        (FLAGS_CHANGED, 56, OPTION),
        (FLAGS_CHANGED, 58, 0),
    ] {
        if let Some(key) = control.event(kind, code, flags, false) {
            assert!(hold.key(key, now).command.is_none());
        }
        now += 2_000;
        assert!(hold.tick(now).command.is_none(), "a dictation started");
    }
    assert!(!control.held());
}

#[test]
fn a_chord_with_control_is_refused() {
    for text in ["control+option+m", "ctrl+shift+m"] {
        let error = text.parse::<Chord>().unwrap_err();
        assert!(error.contains("Control"), "{error}");
    }
}

#[test]
fn a_chord_needs_two_modifiers_and_one_letter() {
    for text in [
        "",
        "m",
        "shift+m",
        "option+m",
        "option+shift",
        "option+shift+m+n",
        "option+shift+f5",
        "option+shift+é",
    ] {
        assert!(text.parse::<Chord>().is_err(), "{text:?}");
    }
    let chord: Chord = " Cmd + Shift + E ".parse().unwrap();
    assert!(chord.command && chord.shift && !chord.option);
    assert_eq!(chord.key_code(), 14);
}

#[test]
fn the_shortcut_setting_survives_saving_and_a_bad_one_costs_only_the_shortcut() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("speech.json");
    let write = |extra: &str| {
        std::fs::write(
            &path,
            format!(
                r#"{{"provider":"local-whisper","local_endpoint":"http://127.0.0.1:17863"{extra}}}"#
            ),
        )
        .unwrap();
        Settings::load(&path).unwrap()
    };
    assert_eq!(write("").engine_chord(), Ok(Some(Chord::default())));
    assert_eq!(
        write(r#","engine_shortcut":"off""#).engine_chord(),
        Ok(None)
    );
    let custom = write(r#","engine_shortcut":"command+option+e""#);
    assert_eq!(custom.engine_chord().unwrap().unwrap().key_code(), 14);
    custom.save(&path).unwrap();
    assert_eq!(Settings::load(&path).unwrap(), custom);
    let bad = write(r#","engine_shortcut":"control+m""#);
    assert!(bad.engine_chord().is_err());
    assert_eq!(bad.provider, Provider::LocalWhisper);
    // Not written unless chosen: an older build refuses unknown fields.
    write("").save(&path).unwrap();
    assert!(
        !std::fs::read_to_string(&path)
            .unwrap()
            .contains("engine_shortcut")
    );
}

#[test]
fn presses_cycle_through_ready_engines_only() {
    let ready = Availability {
        cloud: ok(),
        parakeet: no("model not installed"),
        streaming: no("model not installed"),
        whisper: ok(),
    };
    let current = Provider::Deepgram;
    let mut s = Switcher::default();
    assert_eq!(
        first_press(&mut s, &current, &ready, false, 0),
        Press::Show("Local Whisper".into())
    );
    assert_eq!(
        s.press(Some(&current), &ready, false, 100),
        Press::Show("Deepgram with Whisper backup".into())
    );
    // Back to where it started, so a run can be abandoned.
    assert_eq!(
        s.press(Some(&current), &ready, false, 200),
        Press::Show("Deepgram".into())
    );
}

#[test]
fn an_engine_not_yet_checked_is_not_offered() {
    let mut s = Switcher::default();
    let ready = Availability {
        whisper: ok(),
        ..Default::default()
    };
    assert_eq!(
        first_press(&mut s, &Provider::LocalWhisper, &ready, false, 0),
        Press::Nothing("No other engine is ready · Local Whisper".into())
    );
    assert_eq!(s.due(u64::MAX), None);
}

#[test]
fn nothing_is_applied_until_the_notice_goes_away() {
    let mut s = Switcher::default();
    let current = Provider::Deepgram;
    first_press(&mut s, &current, &all_ready(), false, 1_000);
    assert_eq!(s.due(1_000 + COMMIT_MS - 1), None);
    // Another press restarts the wait.
    s.press(Some(&current), &all_ready(), false, 1_000 + COMMIT_MS - 1);
    assert_eq!(s.due(1_000 + COMMIT_MS), None);
    assert_eq!(
        s.due(1_000 + 2 * COMMIT_MS - 1),
        Some(Provider::LocalParakeet)
    );
    assert_eq!(s.due(u64::MAX), None, "applied once");
}

#[test]
fn presses_made_while_checking_are_counted() {
    let mut s = Switcher::default();
    let current = Provider::Deepgram;
    let unknown = Availability::default();
    assert_eq!(s.press(Some(&current), &unknown, false, 0), Press::Check);
    assert_eq!(s.press(Some(&current), &unknown, false, 10), Press::Wait);
    assert_eq!(
        s.checked(Some(&current), &all_ready(), false, 20),
        Some(Press::Show("Local Parakeet".into()))
    );
}

#[test]
fn a_dictation_cancels_a_pending_switch() {
    let mut s = Switcher::default();
    first_press(&mut s, &Provider::Deepgram, &all_ready(), false, 0);
    s.cancel();
    assert_eq!(s.due(u64::MAX), None);
    // A look that finishes after the cancel changes nothing either.
    s.press(Some(&Provider::Deepgram), &all_ready(), false, 0);
    s.cancel();
    assert_eq!(
        s.checked(Some(&Provider::Deepgram), &all_ready(), false, 0),
        None
    );
}

#[test]
fn offline_all_offers_no_cloud_engine() {
    let mut s = Switcher::default();
    let current = Provider::LocalStreaming;
    let mut shown = vec![first_press(&mut s, &current, &all_ready(), true, 0)];
    for _ in 0..3 {
        shown.push(s.press(Some(&current), &all_ready(), true, 0));
    }
    let shown: Vec<String> = shown
        .into_iter()
        .map(|p| match p {
            Press::Show(text) => text,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        shown,
        [
            "Local Parakeet",
            "Local Whisper",
            "Local streaming",
            "Local Parakeet"
        ]
    );
}

#[test]
fn unready_menu_entries_say_why_and_unknown_ones_stay_open() {
    let mut a = Availability {
        parakeet: no("model not installed"),
        ..Default::default()
    };
    assert_eq!(
        menu_label(
            &Provider::LocalParakeet,
            a.blocked(&Provider::LocalParakeet)
        ),
        "Local Parakeet — model not installed"
    );
    assert!(a.blocked(&Provider::DeepgramThenParakeet).is_some());
    assert_eq!(a.blocked(&Provider::Deepgram), None);
    assert_eq!(a.blocked(&Provider::LocalWhisper), None);
    assert_eq!(menu_label(&Provider::Deepgram, None), "Deepgram");
    // A backup needs no key: it runs on its local engine without one.
    a.cloud = no("no Deepgram key");
    a.whisper = ok();
    assert!(a.blocked(&Provider::Deepgram).is_some());
    assert_eq!(a.blocked(&Provider::DeepgramThenWhisper), None);
    // The timer's look does not read the Keychain. A key may have been added
    // since, so it reopens the entry; a key already found stays found.
    a.update(Availability {
        parakeet: ok(),
        ..Default::default()
    });
    assert_eq!(a.blocked(&Provider::Deepgram), None);
    assert_eq!(a.blocked(&Provider::LocalParakeet), None);
    let mut found = all_ready();
    found.update(Availability::default());
    assert_eq!(found.cloud, ok());
}

#[test]
fn the_recording_label_names_the_engine_that_will_run() {
    use murmur::indicator::Look;
    let w = LocalEngine::Whisper;
    assert_eq!(tag(&Provider::Deepgram, w, false), "☁︎ Nova-3");
    assert_eq!(tag(&Provider::Deepgram, w, true), "⌂ Whisper");
    assert_eq!(tag(&Provider::DeepgramThenParakeet, w, false), "☁︎→⌂");
    assert_eq!(tag(&Provider::DeepgramThenParakeet, w, true), "⌂ Parakeet");
    assert_eq!(tag(&Provider::LocalStreaming, w, true), "⌂ Streaming");
    assert_eq!(
        Look::Listening.activity_text("⌂ Whisper").as_deref(),
        Some("Recording · ⌂ Whisper")
    );
    assert_eq!(
        Look::Listening.activity_text("").as_deref(),
        Some("Recording")
    );
    // Not before the microphone delivers, and not over a live partial.
    assert_eq!(
        Look::Starting.activity_text("⌂ Whisper").as_deref(),
        Some("Starting microphone…")
    );
    assert_eq!(
        Look::Live.activity_text("⌂ Whisper").as_deref(),
        Some("Recording")
    );
    assert_eq!(Look::Idle.activity_text("⌂ Whisper"), None);
}

fn install(root: &std::path::Path, model: &str) {
    let revision = root.join(model).join("abc");
    std::fs::create_dir_all(&revision).unwrap();
    std::fs::write(root.join(model).join("selected"), "abc\n").unwrap();
    std::fs::write(revision.join(".fotw-speechd-complete.json"), "{}").unwrap();
}

#[test]
fn a_half_installed_model_is_not_installed() {
    let root = tempfile::tempdir().unwrap();
    assert!(!model_installed(root.path(), "m"));
    install(root.path(), "m");
    assert!(model_installed(root.path(), "m"));
    std::fs::write(root.path().join("m/selected"), "other").unwrap();
    assert!(!model_installed(root.path(), "m"));
    std::fs::write(root.path().join("m/selected"), "").unwrap();
    assert!(!model_installed(root.path(), "m"));
}

#[tokio::test]
async fn local_engines_are_checked_without_loading_a_model() {
    let root = tempfile::tempdir().unwrap();
    install(root.path(), "parakeet-unified");
    // Nothing listens on this port once the listener is dropped.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let dead = format!("http://127.0.0.1:{port}");
    let look = |helper, language| {
        let dead = dead.clone();
        let root = root.path().to_owned();
        async move { check_local(helper, Some(&root), Some(&dead), language).await }
    };
    let a = look(true, "en").await;
    assert_eq!(a.parakeet, no("model not installed"), "no speech gate yet");
    assert_eq!(a.streaming, no("model not installed"));
    assert_eq!(a.whisper, no("engine not running"));
    assert_eq!(a.cloud, None);
    install(root.path(), "silero-vad");
    install(root.path(), "nemotron-3.5");
    let a = look(true, "en").await;
    assert_eq!((a.parakeet, a.streaming), (ok(), ok()));
    let a = look(true, "de").await;
    assert_eq!((a.parakeet, a.streaming), (no("English only"), ok()));
    let a = look(false, "en").await;
    assert_eq!(a.parakeet, no("not in this build"));
}

/// The same refusals as a spoken switch, since the look above loads nothing.
#[test]
fn applying_a_candidate_uses_the_spoken_switch_rules() {
    use murmur::engine_command::{Decision, switch};
    let current = Provider::Deepgram;
    let loading = Err("Local Parakeet is still loading its model".to_string());
    let d = switch(
        Provider::LocalParakeet,
        Some(&current),
        false,
        &loading,
        &Ok(()),
    );
    assert!(matches!(d, Decision::Refuse(ref m) if m.contains("staying on Deepgram")));
    let d = switch(
        Provider::LocalParakeet,
        Some(&current),
        false,
        &Ok(()),
        &Ok(()),
    );
    assert!(matches!(
        d,
        Decision::Switch {
            to: Provider::LocalParakeet,
            ..
        }
    ));
}
