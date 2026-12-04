use murmur::insertion::{Target, allowed, selection_write_supported};

#[test]
fn recognized_fields_require_writable_selected_text() {
    for role in ["AXTextField", "AXTextArea", "AXComboBox"] {
        assert!(selection_write_supported(
            "com.example.editor",
            role,
            "",
            true
        ));
        assert!(!selection_write_supported(
            "com.example.editor",
            role,
            "",
            false
        ));
        for subrole in ["AXSecureTextField", "AXPasswordField"] {
            assert!(!selection_write_supported(
                "com.example.editor",
                role,
                subrole,
                true
            ));
        }
    }
    for role in [
        "AXButton",
        "AXGroup",
        "AXWebArea",
        "AXStaticText",
        "AXSecureTextField",
    ] {
        assert!(!selection_write_supported(
            "com.example.editor",
            role,
            "",
            true
        ));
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

mod start {
    use murmur::insertion::{ACCESSIBILITY_ATTRIBUTES, Preflight, Probe, preflight};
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
            Preflight::Refuse(Failure::NoFocusedField)
        );
        assert_eq!(
            preflight(Some(Probe::NotEditable), true),
            Preflight::ReviewOnly
        );
    }

    #[test]
    fn accessibility_initialization_requests_both_chromium_and_electron_attributes() {
        assert_eq!(
            ACCESSIBILITY_ATTRIBUTES,
            ["AXManualAccessibility", "AXEnhancedUserInterface"]
        );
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

mod direct_delivery {
    use super::target;
    use murmur::{
        core::{CompletionEffect, Dictation},
        insertion::{InsertionAdapter, Target, insert_at_original_focus},
        local_delivery::{Failure, Outcome},
    };

    struct Adapter {
        current: Result<Target, Failure>,
        write_result: Result<(), Failure>,
        same_element: bool,
        writes: Vec<(u64, String)>,
    }

    impl InsertionAdapter for Adapter {
        type Focus = Target;

        fn current_focus(&mut self) -> Result<Target, Failure> {
            self.current.clone()
        }

        fn target(focus: &Target) -> &Target {
            focus
        }

        fn same_focus(&self, _: &Target, _: &Target) -> bool {
            self.same_element
        }

        fn replace_selection(&mut self, focus: &Target, text: &str) -> Result<(), Failure> {
            self.writes.push((focus.element, text.into()));
            self.write_result
        }
    }

    #[test]
    fn unsafe_targets_leave_the_original_and_new_field_untouched() {
        for (current, same_element, expected) in [
            (
                Ok(Target {
                    pid: 43,
                    ..target()
                }),
                true,
                Failure::TargetChanged,
            ),
            (Ok(target()), false, Failure::TargetChanged),
            (
                Ok(Target {
                    secure: true,
                    ..target()
                }),
                true,
                Failure::SecureTarget,
            ),
            (
                Ok(Target {
                    editable: false,
                    ..target()
                }),
                true,
                Failure::UnsupportedTarget,
            ),
            (
                Err(Failure::AccessibilityUnavailable),
                true,
                Failure::AccessibilityUnavailable,
            ),
        ] {
            let mut adapter = Adapter {
                current,
                same_element,
                write_result: Ok(()),
                writes: vec![],
            };
            assert_eq!(
                insert_at_original_focus(&mut adapter, &mut Some(target()), "Café 👋"),
                Err(expected)
            );
            assert!(adapter.writes.is_empty());
        }
    }

    #[test]
    fn only_the_first_live_completion_inserts_unicode_at_the_original_element() {
        let mut adapter = Adapter {
            current: Ok(target()),
            same_element: true,
            write_result: Ok(()),
            writes: vec![],
        };
        let mut core = Dictation::default();
        assert!(core.start_manual());
        let mut original = Some(adapter.current_focus().unwrap());
        let cancelled = core.generation();
        assert!(core.stop());
        assert!(core.cancel());
        assert!(core.start_manual());
        original.replace(adapter.current_focus().unwrap());
        let live = core.generation();
        assert!(core.stop());

        for (generation, text) in [
            (cancelled, "stale"),
            (live, "Café 👋 日本語"),
            (live, "duplicate"),
        ] {
            if let Some(CompletionEffect::Transcript(text)) =
                core.complete(generation, Ok(text.into()))
            {
                assert_eq!(
                    insert_at_original_focus(&mut adapter, &mut original, &text),
                    Ok(Outcome::SelectionWritten)
                );
            }
        }
        assert_eq!(adapter.writes, [(7, "Café 👋 日本語".into())]);
        assert_eq!(
            insert_at_original_focus(&mut adapter, &mut original, "retry"),
            Err(Failure::MissingTarget)
        );
    }
    #[test]
    fn control_text_is_refused_and_a_failed_write_is_never_retried() {
        let mut adapter = Adapter {
            current: Ok(target()),
            same_element: true,
            write_result: Err(Failure::SelectionWriteFailed),
            writes: vec![],
        };
        assert_eq!(
            insert_at_original_focus(&mut adapter, &mut Some(target()), "echo hi\n"),
            Err(Failure::UnsupportedText)
        );
        assert!(adapter.writes.is_empty());

        let mut original = Some(target());
        assert_eq!(
            insert_at_original_focus(&mut adapter, &mut original, "Café 👋"),
            Err(Failure::SelectionWriteFailed)
        );
        assert_eq!(
            insert_at_original_focus(&mut adapter, &mut original, "Café 👋"),
            Err(Failure::MissingTarget)
        );
        assert_eq!(adapter.writes.len(), 1);
    }
}

#[test]
fn terminal_text_areas_are_not_automatic_insertion_targets() {
    for bundle in [
        "com.apple.Terminal",
        "com.googlecode.iterm2",
        "com.mitchellh.ghostty",
    ] {
        assert!(!selection_write_supported(bundle, "AXTextArea", "", true));
    }
}
