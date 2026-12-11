use murmur::insertion::{Target, allowed};
#[test]
fn only_text_roles_without_secure_markers_are_eligible() {
    use murmur::insertion::text_role;
    for role in ["AXTextField", "AXTextArea", "AXComboBox"] {
        assert!(text_role(role, ""));
        for subrole in ["AXSecureTextField", "AXPasswordField"] {
            assert!(!text_role(role, subrole));
        }
    }
    for role in [
        "AXButton",
        "AXGroup",
        "AXScrollArea",
        "AXStaticText",
        "AXSecureTextField",
    ] {
        assert!(!text_role(role, ""));
    }
}
fn target() -> Target {
    Target {
        pid: 42,
        element: 7,
        secure: false,
        editable: true,
    }
}
#[test]
fn focus_drift_passwords_and_noneditors_block_insertion() {
    let initial = target();
    assert!(allowed(&initial, &initial, "Hello 👋"));
    let mut changed = target();
    changed.pid = 43;
    assert!(!allowed(&initial, &changed, "hello"));
    let mut changed = target();
    changed.element = 8;
    assert!(!allowed(&initial, &changed, "hello"));
    let mut secure = target();
    secure.secure = true;
    assert!(!allowed(&secure, &secure, "hello"));
    let mut unsupported = target();
    unsupported.editable = false;
    assert!(!allowed(&unsupported, &unsupported, "hello"));
    assert!(!allowed(&initial, &initial, ""));
}
#[test]
fn linebreaks_and_control_characters_never_become_automatic_submit_keys() {
    let t = target();
    assert!(!allowed(&t, &t, "echo hi\n"));
    assert!(!allowed(&t, &t, "hi\r"));
    assert!(!allowed(&t, &t, "hi\t"));
}

#[test]
fn a_new_or_missing_window_observation_blocks_delivery() {
    use murmur::insertion::same_window;
    let equal = |before: &u64, after: &u64| before == after;
    assert!(same_window(Some(&7), Some(&7), equal));
    assert!(!same_window(Some(&7), Some(&8), equal));
    assert!(same_window::<u64>(None, None, equal));
    assert!(!same_window(Some(&7), None, equal));
    assert!(!same_window(None, Some(&7), equal));
}

mod settle {
    use murmur::insertion::{FOCUS_STEP, FOCUS_WAIT, Probe, settle_focus_with_clock};
    use std::cell::Cell;
    use std::time::Duration;

    /// Runs `settle_focus` over scripted probes with a fake sleep; returns (result, probes, slept).
    fn run(script: &[Option<Probe>]) -> (Option<Probe>, usize, Duration) {
        let calls = Cell::new(0);
        let slept = Cell::new(Duration::ZERO);
        let result = settle_focus_with_clock(
            || {
                let i = calls.get();
                calls.set(i + 1);
                script[i.min(script.len() - 1)]
            },
            |probe| *probe,
            |step| slept.set(slept.get() + step),
            || slept.get(),
        );
        (result, calls.get(), slept.get())
    }

    #[test]
    fn editable_focus_is_used_without_waiting() {
        assert_eq!(
            run(&[Some(Probe::Editable)]),
            (Some(Probe::Editable), 1, Duration::ZERO)
        );
    }

    #[test]
    fn browser_tree_that_appears_later_is_found() {
        // Chrome reports nothing, then its web area, then the composer.
        let (result, probes, slept) =
            run(&[None, None, Some(Probe::NotEditable), Some(Probe::Editable)]);
        assert_eq!(result, Some(Probe::Editable));
        assert_eq!(probes, 4);
        assert_eq!(slept, FOCUS_STEP * 3);
    }

    #[test]
    fn secure_fields_stop_immediately() {
        assert_eq!(
            run(&[Some(Probe::Secure)]),
            (Some(Probe::Secure), 1, Duration::ZERO)
        );
    }

    #[test]
    fn gives_up_at_the_budget_with_the_last_observation() {
        let (result, probes, slept) = run(&[None]);
        assert_eq!(result, None);
        assert_eq!(slept, FOCUS_WAIT);
        assert_eq!(
            probes as u32,
            FOCUS_WAIT.as_millis() as u32 / FOCUS_STEP.as_millis() as u32 + 1
        );
        let (result, _, slept) = run(&[Some(Probe::NotEditable)]);
        assert_eq!(result, Some(Probe::NotEditable));
        assert_eq!(slept, FOCUS_WAIT);
    }

    #[test]
    fn budget_matches_the_issue() {
        assert_eq!(FOCUS_STEP, Duration::from_millis(50));
        assert_eq!(FOCUS_WAIT, Duration::from_millis(750));
    }
}

mod start {
    use murmur::insertion::{Preflight, Probe, initialized_focus, preflight};
    use murmur::local_delivery::Failure;

    #[test]
    fn remote_review_does_not_require_a_local_target() {
        assert_eq!(preflight(None, true), Preflight::ReviewOnly);
    }

    #[test]
    fn known_targets_keep_their_existing_decisions() {
        assert_eq!(preflight(Some(Probe::Editable), false), Preflight::Use);
        assert_eq!(
            preflight(Some(Probe::Editable), true),
            Preflight::ReviewOnly
        );
        for remote in [false, true] {
            assert_eq!(
                preflight(Some(Probe::Secure), remote),
                Preflight::Refuse(Failure::SecureTarget)
            );
        }
        assert_eq!(
            preflight(Some(Probe::NotEditable), false),
            Preflight::Refuse(Failure::UnsupportedTarget)
        );
        assert_eq!(
            preflight(Some(Probe::NotEditable), true),
            Preflight::ReviewOnly
        );
    }

    #[test]
    fn accessibility_requests_precede_focus_reads_and_allow_missing_apps() {
        use std::cell::RefCell;

        for app in [Some("Electron app"), None] {
            let calls = RefCell::new(Vec::new());
            let focused = initialized_focus(
                app.as_ref(),
                |_, name| {
                    // An unsupported native request yields no focus information.
                    calls.borrow_mut().push(name);
                },
                || {
                    calls.borrow_mut().push("system focus");
                    None
                },
                |_| {
                    calls.borrow_mut().push("app focus");
                    Some(Probe::NotEditable)
                },
            );
            if app.is_some() {
                assert_eq!(focused, Some(Probe::NotEditable));
                assert_eq!(
                    *calls.borrow(),
                    [
                        "AXManualAccessibility",
                        "AXEnhancedUserInterface",
                        "system focus",
                        "app focus",
                    ]
                );
            } else {
                assert_eq!(focused, None);
                assert_eq!(*calls.borrow(), ["system focus"]);
            }
        }
    }
}
#[test]
fn missing_local_target_is_refused_before_recording() {
    use murmur::{
        insertion::{Preflight, preflight},
        local_delivery::Failure,
    };
    assert_eq!(
        preflight(None, false),
        Preflight::Refuse(Failure::NoFocusedField)
    );
    assert!(
        !Failure::NoFocusedField
            .message()
            .contains("Transcript ready")
    );
}

#[test]
fn slow_accessibility_probes_consume_the_focus_budget() {
    use murmur::insertion::{Probe, settle_focus_with_clock};
    use std::{cell::Cell, time::Duration};
    let elapsed = Cell::new(Duration::ZERO);
    let calls = Cell::new(0);
    let slept = Cell::new(Duration::ZERO);
    let result = settle_focus_with_clock(
        || {
            let call = calls.get();
            calls.set(call + 1);
            elapsed.set(elapsed.get() + Duration::from_millis(if call == 0 { 600 } else { 200 }));
            (call > 0).then_some(Probe::Editable)
        },
        |probe| *probe,
        |step| {
            slept.set(slept.get() + step);
            elapsed.set(elapsed.get() + step);
        },
        || elapsed.get(),
    );
    assert_eq!(
        result, None,
        "a field first exposed after the deadline cannot authorize capture"
    );
    assert_eq!(calls.get(), 2);
    assert_eq!(slept.get(), Duration::from_millis(50));
}

mod direct {
    use murmur::core::{CompletionEffect, Dictation};
    use murmur::insertion::{Target, insert_original};
    use murmur::local_delivery::Failure;

    fn field() -> Target {
        Target {
            pid: 7,
            element: 1,
            secure: false,
            editable: true,
        }
    }

    #[test]
    fn blocked_targets_never_reach_the_writer() {
        let original = field();
        for (current, same, expected) in [
            (None, true, Failure::TargetChanged),
            (
                Some(Target { pid: 8, ..field() }),
                true,
                Failure::TargetChanged,
            ),
            (
                Some(Target {
                    element: 2,
                    ..field()
                }),
                true,
                Failure::TargetChanged,
            ),
            (Some(field()), false, Failure::TargetChanged),
            (
                Some(Target {
                    secure: true,
                    ..field()
                }),
                true,
                Failure::SecureTarget,
            ),
            (
                Some(Target {
                    editable: false,
                    ..field()
                }),
                true,
                Failure::UnsupportedTarget,
            ),
        ] {
            assert_eq!(
                insert_original(
                    &original,
                    |t| t,
                    || current,
                    |_, _| same,
                    |_, _| panic!("blocked target reached writer"),
                    "Café 👋"
                ),
                Err(expected),
            );
        }
    }

    #[test]
    fn only_the_accepted_completion_writes_unicode_to_the_original_field() {
        let mut core = Dictation::default();
        let mut writes = Vec::new();
        assert!(core.start_manual());
        let cancelled = core.generation();
        assert!(core.stop());
        assert!(core.cancel());
        assert!(core.start_manual());
        let live = core.generation();
        assert!(core.stop());
        for (generation, result) in [(cancelled, "stale"), (live, "Café 👋"), (live, "duplicate")]
        {
            if let Some(CompletionEffect::Transcript(text)) =
                core.complete(generation, Ok(result.into()))
            {
                insert_original(
                    &field(),
                    |t| t,
                    || Some(field()),
                    |_, _| true,
                    |target, text| {
                        writes.push((target.pid, target.element, text.to_owned()));
                        Ok(())
                    },
                    &text,
                )
                .unwrap();
            }
        }
        assert_eq!(writes, [(7, 1, "Café 👋".to_owned())]);
    }
}
