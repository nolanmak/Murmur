//! Policy for writing text to a retained Accessibility element.
use crate::local_delivery::{Failure, Outcome};

pub fn selection_write_supported(bundle: &str, role: &str, subrole: &str, settable: bool) -> bool {
    settable
        && text_role(role, subrole)
        && !matches!(
            bundle,
            "com.apple.Terminal" | "com.googlecode.iterm2" | "com.mitchellh.ghostty"
        )
}

pub fn text_role(role: &str, subrole: &str) -> bool {
    matches!(role, "AXTextField" | "AXTextArea" | "AXComboBox")
        && !subrole.contains("Secure")
        && !subrole.contains("Password")
}

/// Compare two observations of the focused window.
pub fn same_window<T>(
    before: Option<&T>,
    after: Option<&T>,
    equal: impl FnOnce(&T, &T) -> bool,
) -> bool {
    match (before, after) {
        (Some(before), Some(after)) => equal(before, after),
        (None, None) => true,
        _ => false,
    }
}
#[derive(Clone, Debug)]
pub struct Target {
    pub pid: i32,
    pub element: u64,
    pub secure: bool,
    pub editable: bool,
}
pub fn allowed(a: &Target, b: &Target, text: &str) -> bool {
    validate(a, b, text).is_ok()
}

fn validate(before: &Target, after: &Target, text: &str) -> Result<(), Failure> {
    if before.secure || after.secure {
        return Err(Failure::SecureTarget);
    }
    if !before.editable || !after.editable {
        return Err(Failure::UnsupportedTarget);
    }
    if before.pid <= 0 || before.pid != after.pid || before.element != after.element {
        return Err(Failure::TargetChanged);
    }
    if text.trim().is_empty() || text.chars().any(char::is_control) {
        return Err(Failure::UnsupportedText);
    }
    Ok(())
}

/// An adapter retains native identity and addresses writes to that element.
pub trait InsertionAdapter {
    type Focus;

    fn current_focus(&mut self) -> Result<Self::Focus, Failure>;
    fn target(focus: &Self::Focus) -> &Target;
    fn same_focus(&self, original: &Self::Focus, current: &Self::Focus) -> bool;
    fn replace_selection(&mut self, original: &Self::Focus, text: &str) -> Result<(), Failure>;
}

/// Consume the captured target even on failure. A fresh attempt must capture new focus.
pub fn insert_at_original_focus<A: InsertionAdapter>(
    adapter: &mut A,
    original: &mut Option<A::Focus>,
    text: &str,
) -> Result<Outcome, Failure> {
    let original = original.take().ok_or(Failure::MissingTarget)?;
    let current = adapter.current_focus()?;
    validate(A::target(&original), A::target(&current), text)?;
    if !adapter.same_focus(&original, &current) {
        return Err(Failure::TargetChanged);
    }
    adapter.replace_selection(&original, text)?;
    Ok(Outcome::SelectionWritten)
}

/// How the focused element looks to Accessibility right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probe {
    Editable,
    Secure,
    NotEditable,
}
/// What to do with the focus observed when dictation starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preflight {
    /// Deliver into this focused field.
    Use,
    /// Remote review records without authorizing local insertion.
    ReviewOnly,
    Refuse(Failure),
}
pub fn preflight(seen: Option<Probe>, remote: bool) -> Preflight {
    match seen {
        Some(Probe::Secure) => Preflight::Refuse(Failure::SecureTarget),
        Some(Probe::Editable) if !remote => Preflight::Use,
        Some(Probe::NotEditable) | None if !remote => Preflight::Refuse(Failure::NoFocusedField),
        _ => Preflight::ReviewOnly,
    }
}
/// Application-level requests for exposing Chromium and Electron accessibility trees.
pub const ACCESSIBILITY_ATTRIBUTES: [&str; 2] =
    ["AXManualAccessibility", "AXEnhancedUserInterface"];
