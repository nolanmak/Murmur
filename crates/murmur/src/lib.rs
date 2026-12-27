pub mod bundle;
pub mod capture;
pub mod config;
pub mod control_key;
pub mod core;
pub mod indicator;
pub mod insertion;
pub mod local_clipboard;
pub mod local_delivery;
pub mod permissions;
pub mod platform;
pub mod readiness;
pub mod recovery;
pub mod remote;
pub mod remote_clipboard;
pub mod remote_review;
pub mod remote_session;
pub mod resample;
pub mod space_hotkey;
pub mod streaming;
pub mod transcript;
pub mod x11_shortcut;

pub mod engine_command;
pub mod engine_hotkey;
pub mod fallback;
pub mod local_parakeet;
pub mod local_streaming;
pub mod local_stt;
pub mod speech;
pub mod speechd;

pub mod vocabulary;

pub mod language;

pub mod language_catalog;

pub mod vocabulary_editor;

pub mod agent;
pub mod cleanup;
pub mod cleanup_config;
pub mod cleanup_http;
pub mod self_heal;

/// Whether this process runs dictation inside a host app (the merged Murmur
/// app) instead of as its own app. Always false off macOS.
#[must_use]
pub fn embedded() -> bool {
    #[cfg(target_os = "macos")]
    {
        platform::macos_embed::embedded()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// What the user calls dictation's menu: the standalone app's "Control"
/// menu-bar item, or the host app's Dictation submenu.
#[must_use]
pub fn menu_name() -> &'static str {
    if embedded() { "Dictation" } else { "Control" }
}
