//! Local insertion outcomes. Messages contain no clipboard or transcript data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    AccessibilityWriteAccepted,
}
impl Outcome {
    pub fn message(self) -> &'static str {
        match self {
            Self::AccessibilityWriteAccepted => "Text sent · verify text in target",
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    NoFocusedField,
    MissingTarget,
    TargetChanged,
    SecureTarget,
    UnsupportedTarget,
    UnsupportedClipboard,
    ClipboardChanged,
    ClipboardWriteFailed,
    PendingRestore,
    PasteDispatchFailed,
    AccessibilityWriteFailed,
}
impl Failure {
    pub fn message(self) -> &'static str {
        match self {
            Self::NoFocusedField => "No text field found · click into a text field and try again",
            Self::SecureTarget => "Choose a supported text field. Password fields are blocked",
            Self::UnsupportedTarget => {
                "This field does not support dictation · choose an editable text field"
            }
            _ => self.recovery_message(false),
        }
    }

    pub fn recovery_message(self, pending_restore: bool) -> &'static str {
        macro_rules! recovery {
            ($reason:literal) => {
                if pending_restore {
                    concat!(
                        "Transcript ready · ",
                        $reason,
                        ". Restore previous clipboard first"
                    )
                } else {
                    concat!("Transcript ready · ", $reason, ". Use Copy Last Transcript")
                }
            };
        }
        match self {
            Self::NoFocusedField => self.message(),
            Self::MissingTarget => recovery!("no original target"),
            Self::TargetChanged => recovery!("focus changed"),
            Self::SecureTarget => recovery!("password field blocked"),
            Self::UnsupportedTarget => recovery!("field unsupported"),
            Self::UnsupportedClipboard => recovery!("clipboard format unsupported"),
            Self::ClipboardChanged => recovery!("clipboard changed"),
            Self::ClipboardWriteFailed => recovery!("clipboard write failed"),
            Self::PendingRestore => {
                "Transcript ready · Restore previous clipboard before copying or pasting"
            }
            Self::PasteDispatchFailed => recovery!("paste not sent"),
            Self::AccessibilityWriteFailed => recovery!("text write failed"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyFailure {
    PendingRestore,
    WriteFailedAfterClear,
}
impl CopyFailure {
    pub fn message(self) -> &'static str {
        match self {
            Self::PendingRestore => "Restore previous clipboard before copying transcript",
            Self::WriteFailedAfterClear => {
                "Clipboard write failed; clipboard may have changed · transcript retained"
            }
        }
    }
}
pub trait CopyBoard {
    /// User explicitly requested replacement; failure may leave modified contents.
    fn overwrite_with_text(&mut self, text: &str) -> Result<(), CopyFailure>;
}
pub fn copy_transcript(
    board: &mut impl CopyBoard,
    pending_restore: bool,
    text: &str,
) -> Result<(), CopyFailure> {
    if pending_restore {
        return Err(CopyFailure::PendingRestore);
    }
    board.overwrite_with_text(text)
}
