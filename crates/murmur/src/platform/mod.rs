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
#[allow(dead_code)] // Used by the native dictation shell.
mod macos_sleep;

#[cfg(target_os = "macos")]
pub mod macos_cleanup;

#[cfg(target_os = "macos")]
pub mod macos_transcription;

#[cfg(any(target_os = "linux", all(test, unix)))]
pub mod linux;
