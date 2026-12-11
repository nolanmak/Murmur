use murmur::local_delivery::{Failure, Outcome};
#[test]
fn every_delivery_failure_has_an_actionable_bounded_message() {
    for failure in [
        Failure::MissingTarget,
        Failure::TargetChanged,
        Failure::SecureTarget,
        Failure::UnsupportedClipboard,
        Failure::ClipboardChanged,
        Failure::ClipboardWriteFailed,
        Failure::PendingRestore,
        Failure::PasteDispatchFailed,
        Failure::AccessibilityWriteFailed,
    ] {
        let message = failure.message();
        assert!(message.len() < 110);
        assert!(message.contains("Transcript") || matches!(failure, Failure::SecureTarget));
        assert!(!message.contains("Text inserted"));
    }
    assert_eq!(
        Outcome::AccessibilityWriteAccepted.message(),
        "Text sent · verify text in target"
    );
}
#[test]
fn clipboard_failures_distinguish_unsupported_changed_and_pending() {
    assert!(Failure::UnsupportedClipboard.message().contains("format"));
    assert!(Failure::ClipboardChanged.message().contains("changed"));
    assert!(Failure::PendingRestore.message().contains("Restore"));
}

#[test]
fn manual_copy_failure_is_not_reported_as_success_and_pending_restore_blocks_it() {
    use murmur::local_delivery::{CopyBoard, CopyFailure, copy_transcript};
    struct FakeCopy {
        attempts: usize,
        fail: bool,
    }
    impl CopyBoard for FakeCopy {
        fn overwrite_with_text(&mut self, _: &str) -> Result<(), CopyFailure> {
            self.attempts += 1;
            if self.fail {
                Err(CopyFailure::WriteFailedAfterClear)
            } else {
                Ok(())
            }
        }
    }
    let transcript = "Café 👋";
    let mut board = FakeCopy {
        attempts: 0,
        fail: true,
    };
    assert_eq!(
        copy_transcript(&mut board, true, transcript),
        Err(CopyFailure::PendingRestore)
    );
    assert_eq!(board.attempts, 0);
    assert_eq!(
        copy_transcript(&mut board, false, transcript),
        Err(CopyFailure::WriteFailedAfterClear)
    );
    assert_eq!(board.attempts, 1);
    assert!(
        CopyFailure::WriteFailedAfterClear
            .message()
            .contains("may have changed")
    );
    assert!(
        !CopyFailure::WriteFailedAfterClear
            .message()
            .contains("copied")
    );
    board.fail = false;
    assert_eq!(copy_transcript(&mut board, false, transcript), Ok(()));
}

#[test]
fn missing_original_target_explains_why_paste_was_skipped() {
    let message = Failure::MissingTarget.message();
    assert!(message.contains("no original target"), "{message}");
    assert!(message.contains("Copy Last Transcript"));
}

#[test]
fn delivery_recovery_accounts_for_transcript_availability_and_clipboard_restore() {
    for (failure, reason) in [
        (Failure::MissingTarget, "no original target"),
        (Failure::TargetChanged, "focus changed"),
        (Failure::SecureTarget, "password field"),
        (Failure::UnsupportedTarget, "field unsupported"),
        (Failure::ClipboardChanged, "clipboard changed"),
        (Failure::ClipboardWriteFailed, "clipboard write failed"),
        (Failure::PasteDispatchFailed, "paste not sent"),
        (Failure::AccessibilityWriteFailed, "text write failed"),
        (
            Failure::UnsupportedClipboard,
            "clipboard format unsupported",
        ),
    ] {
        for pending_restore in [false, true] {
            let message = failure.recovery_message(pending_restore);
            assert!(message.starts_with("Transcript ready"));
            assert!(message.contains(reason));
            assert!(message.len() < 110);
            assert_eq!(
                message.contains("Restore previous clipboard"),
                pending_restore
            );
            assert_eq!(message.contains("Copy Last Transcript"), !pending_restore);
        }
    }
    assert!(!Failure::SecureTarget.message().contains("Transcript ready"));
}

#[test]
fn unsupported_target_preflight_explains_the_rejection_without_promising_a_transcript() {
    let message = Failure::UnsupportedTarget.message();
    assert!(message.contains("does not support dictation"), "{message}");
    assert!(message.contains("choose an editable text field"));
    assert!(!message.contains("Transcript ready"));
    assert!(!message.contains("Copy Last Transcript"));
}
