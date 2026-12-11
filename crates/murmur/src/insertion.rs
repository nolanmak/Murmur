//! Native implementations must retain and compare the actual AX element too.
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
    a.pid > 0
        && a.pid == b.pid
        && a.element == b.element
        && !a.secure
        && !b.secure
        && a.editable
        && b.editable
        && !text.trim().is_empty()
        && !text.chars().any(char::is_control)
}

/// How the focused element looks to Accessibility right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probe {
    Editable,
    Secure,
    NotEditable,
}
pub const FOCUS_STEP: std::time::Duration = std::time::Duration::from_millis(50);
pub const FOCUS_WAIT: std::time::Duration = std::time::Duration::from_millis(750);
/// Re-probes focus while it is missing or not yet editable. Browsers such as Chrome
/// build their accessibility tree asynchronously after it is enabled, so the first
/// read can be empty. Returns the last observation once ready or out of budget.
pub fn settle_focus<T>(
    probe: impl FnMut() -> Option<T>,
    classify: impl Fn(&T) -> Probe,
    sleep: impl FnMut(std::time::Duration),
) -> Option<T> {
    let started = std::time::Instant::now();
    settle_focus_with_clock(probe, classify, sleep, || started.elapsed())
}

/// The injected monotonic clock includes time spent reading accessibility state.
pub fn settle_focus_with_clock<T>(
    mut probe: impl FnMut() -> Option<T>,
    classify: impl Fn(&T) -> Probe,
    mut sleep: impl FnMut(std::time::Duration),
    mut elapsed: impl FnMut() -> std::time::Duration,
) -> Option<T> {
    let started = elapsed();
    loop {
        let seen = probe();
        let kind = seen.as_ref().map(&classify);
        let waited = elapsed().saturating_sub(started);
        if kind == Some(Probe::Secure) {
            return seen;
        }
        if waited > FOCUS_WAIT {
            return None;
        }
        if kind == Some(Probe::Editable) || waited >= FOCUS_WAIT {
            return seen;
        }
        sleep(FOCUS_STEP.min(FOCUS_WAIT - waited));
    }
}

/// What to do with the focus observed when dictation starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preflight {
    /// Deliver into this focused field.
    Use,
    /// Remote review records without authorizing local insertion.
    ReviewOnly,
    Refuse(crate::local_delivery::Failure),
}
pub fn preflight(seen: Option<Probe>, remote: bool) -> Preflight {
    use crate::local_delivery::Failure;
    match seen {
        Some(Probe::Secure) => Preflight::Refuse(Failure::SecureTarget),
        Some(Probe::Editable) if !remote => Preflight::Use,
        Some(Probe::NotEditable) if !remote => Preflight::Refuse(Failure::UnsupportedTarget),
        None if !remote => Preflight::Refuse(Failure::NoFocusedField),
        _ => Preflight::ReviewOnly,
    }
}
/// Application-level requests for exposing Chromium and Electron accessibility trees.
pub const ACCESSIBILITY_ATTRIBUTES: [&str; 2] =
    ["AXManualAccessibility", "AXEnhancedUserInterface"];

pub(crate) fn initialize_accessibility<A>(app: &A, mut request: impl FnMut(&A, &'static str)) {
    for name in ACCESSIBILITY_ATTRIBUTES {
        request(app, name);
    }
}

/// Request Accessibility exposure before reading focus. Unsupported requests
/// leave the focus reads and their eligibility checks in charge.
pub fn initialized_focus<A, T>(
    app: Option<&A>,
    request: impl FnMut(&A, &'static str),
    system_focus: impl FnOnce() -> Option<T>,
    app_focus: impl FnOnce(&A) -> Option<T>,
) -> Option<T> {
    if let Some(app) = app {
        initialize_accessibility(app, request);
    }
    system_focus().or_else(|| app.and_then(app_focus))
}

/// Recheck the original target and write through the platform adapter.
pub fn insert_original<T>(
    original: &T,
    target: impl Fn(&T) -> &Target,
    current: impl FnOnce() -> Option<T>,
    same_identity: impl FnOnce(&T, &T) -> bool,
    write: impl FnOnce(&T, &str) -> Result<(), crate::local_delivery::Failure>,
    text: &str,
) -> Result<(), crate::local_delivery::Failure> {
    use crate::local_delivery::Failure;
    let now = current().ok_or(Failure::TargetChanged)?;
    let before = target(original);
    let after = target(&now);
    if before.secure || after.secure {
        return Err(Failure::SecureTarget);
    }
    if !before.editable || !after.editable {
        return Err(Failure::UnsupportedTarget);
    }
    if !allowed(before, after, text) || !same_identity(original, &now) {
        return Err(Failure::TargetChanged);
    }
    write(original, text)
}
