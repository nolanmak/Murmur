//! Local insertion outcomes. Messages contain no clipboard or transcript data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    SelectionWritten,
}
impl Outcome {
    pub fn message(self) -> &'static str {
        match self {
            Self::SelectionWritten => "Text write accepted · verify text in target",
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
    AccessibilityUnavailable,
    UnsupportedText,
    SelectionWriteFailed,
}
impl Failure {
    pub fn message(self) -> &'static str {
        match self {
            Self::NoFocusedField => "No text field found · click into a text field and try again",
            Self::SecureTarget => "Choose a supported text field. Password fields are blocked",
            Self::AccessibilityUnavailable => {
                "Enable Accessibility in System Settings, then relaunch"
            }
            _ => self.recovery_message(),
        }
    }

    pub fn recovery_message(self) -> &'static str {
        macro_rules! recovery {
            ($reason:literal) => {
                concat!("Transcript ready · ", $reason, ". Use Copy Last Transcript")
            };
        }
        match self {
            Self::NoFocusedField => self.message(),
            Self::MissingTarget => recovery!("no original target"),
            Self::TargetChanged => recovery!("focus changed"),
            Self::SecureTarget => recovery!("password field blocked"),
            Self::UnsupportedTarget => recovery!("field unsupported"),
            Self::AccessibilityUnavailable => recovery!("Accessibility permission missing"),
            Self::UnsupportedText => recovery!("text requires manual paste"),
            Self::SelectionWriteFailed => recovery!("text write failed"),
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
