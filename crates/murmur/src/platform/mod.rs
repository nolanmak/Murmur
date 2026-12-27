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
pub mod macos_embed;

#[cfg(target_os = "macos")]
mod macos_engines;

#[cfg(target_os = "macos")]
mod macos_hotkey;

#[cfg(target_os = "macos")]
mod macos_sleep;

#[cfg(target_os = "macos")]
mod macos_history;

#[cfg(target_os = "macos")]
pub mod macos_cleanup;

#[cfg(target_os = "macos")]
pub mod macos_transcription;

#[cfg(any(target_os = "linux", all(test, unix)))]
pub mod linux;
