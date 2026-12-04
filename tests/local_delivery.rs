use murmur::local_delivery::{Failure, Outcome};
#[test]
fn every_delivery_failure_has_an_actionable_bounded_message() {
    for failure in [
        Failure::MissingTarget,
        Failure::TargetChanged,
        Failure::SecureTarget,
        Failure::UnsupportedTarget,
        Failure::UnsupportedText,
        Failure::SelectionWriteFailed,
    ] {
        let message = failure.message();
        assert!(message.len() < 110);
        assert!(message.contains("Transcript") || matches!(failure, Failure::SecureTarget));
        assert!(!message.contains("Text inserted"));
    }
    assert_eq!(
        Outcome::SelectionWritten.message(),
        "Text write accepted · verify text in target"
    );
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
fn blocked_insertion_offers_explicit_copy_for_a_completed_transcript() {
    for (failure, reason) in [
        (Failure::MissingTarget, "no original target"),
        (Failure::TargetChanged, "focus changed"),
        (Failure::SecureTarget, "password field"),
        (Failure::UnsupportedTarget, "field unsupported"),
        (
            Failure::AccessibilityUnavailable,
            "Accessibility permission missing",
        ),
        (Failure::UnsupportedText, "text requires manual paste"),
        (Failure::SelectionWriteFailed, "text write failed"),
    ] {
        let message = failure.recovery_message();
        assert!(message.starts_with("Transcript ready"));
        assert!(message.contains(reason));
        assert!(message.len() < 110);
        assert!(message.contains("Copy Last Transcript"));
    }
    assert!(!Failure::SecureTarget.message().contains("Transcript ready"));
    assert!(
        !Failure::AccessibilityUnavailable
            .message()
            .contains("Transcript ready")
    );
}
