#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "macos")]
pub mod macos_clipboard;

#[cfg(target_os = "macos")]
pub mod macos_local_clipboard;

#[cfg(target_os = "macos")]
pub mod macos_language;

#[cfg(target_os = "macos")]
pub mod macos_vocabulary;

#[cfg(target_os = "macos")]
mod macos_sleep;

#[cfg(target_os = "macos")]
pub mod macos_cleanup;

#[cfg(target_os = "macos")]
pub mod macos_transcription;

#[cfg(any(target_os = "linux", all(test, unix)))]
pub mod linux;

#[cfg(target_os = "linux")]
pub use linux::run;
#[cfg(target_os = "macos")]
pub use macos::run;

#[cfg(target_os = "macos")]
pub const DESKTOP_HELP: &str = "run     Launch the macOS menu-bar app (use the .app bundle)";
#[cfg(target_os = "linux")]
pub const DESKTOP_HELP: &str =
    "run     Open the Murmur dictation window (Start, Stop, Cancel, Copy transcript)";
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
const UNSUPPORTED_DESKTOP: &str = "Desktop dictation is unavailable on this platform";
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub const DESKTOP_HELP: &str = UNSUPPORTED_DESKTOP;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn run() -> Result<(), String> {
    Err(UNSUPPORTED_DESKTOP.into())
}
