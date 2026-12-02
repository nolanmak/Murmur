#[cfg(any(target_os = "linux", all(target_os = "macos", test)))]
pub mod linux;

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
