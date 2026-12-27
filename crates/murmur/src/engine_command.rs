//! Spoken engine switching (nolanmak/murmur-deprecated#96).
//!
//! A command is the *whole* utterance: the wake word "Murmur" followed by one
//! known phrase, ignoring case and punctuation. Anything else, including the
//! same phrase inside a longer sentence, is ordinary dictation. A recognized
//! command is never inserted, and a switch is refused rather than landing on an
//! engine that cannot transcribe.
//!
//! Two local engines exist (nolanmak/murmur-deprecated#101). "Local" and "backup" mean the default local
//! engine (Parakeet on a new install, Whisper for a settings file from before
//! Parakeet); "Parakeet" and "Whisper" name one, and choosing either makes it
//! the default.
use crate::speech::{LocalEngine, Provider};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// The default local engine.
    Local,
    /// Local Parakeet by name.
    Parakeet,
    /// Local Whisper by name.
    Whisper,
    Deepgram,
    /// Deepgram with the default local engine as backup.
    Backup,
    /// Local streaming dictation (nolanmak/murmur-deprecated#100).
    Streaming,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Use(Target),
    Undo,
    Which,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    /// Save `to` for the next utterance and show `message`.
    Switch { to: Provider, message: String },
    /// Keep the current engine and explain why.
    Refuse(String),
    /// Nothing changes; show `message`.
    Report(String),
}

// Speech engines spell an unfamiliar name in a few ways.
const WAKE_WORDS: &[&str] = &["murmur", "murmer", "murmor", "mermer"];

/// Recognize a command only when it is the entire utterance.
pub fn parse(raw: &str) -> Option<Command> {
    let words: Vec<String> = raw
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    let (wake, rest) = words.split_first()?;
    if !WAKE_WORDS.contains(&wake.as_str()) {
        return None;
    }
    let phrase = rest.join(" ").replace("deep gram", "deepgram");
    Some(match phrase.as_str() {
        "use local" | "switch to local" | "go local" => Command::Use(Target::Local),
        "use streaming" | "switch to streaming" | "use local streaming" => {
            Command::Use(Target::Streaming)
        }
        "use parakeet" | "switch to parakeet" | "use local parakeet" => {
            Command::Use(Target::Parakeet)
        }
        "use whisper" | "switch to whisper" | "use local whisper" => Command::Use(Target::Whisper),
        "use deepgram" | "switch to deepgram" | "use cloud" | "switch to cloud" => {
            Command::Use(Target::Deepgram)
        }
        "use backup"
        | "switch to backup"
        | "use deepgram with backup"
        | "use cloud with backup"
        | "use deepgram with local backup" => Command::Use(Target::Backup),
        "undo" | "switch back" | "go back" => Command::Undo,
        "which engine" | "what engine" | "which model" | "what model" => Command::Which,
        _ => return None,
    })
}

pub fn label(provider: &Provider) -> &'static str {
    match provider {
        Provider::Deepgram => "Deepgram",
        Provider::LocalParakeet => "Local Parakeet",
        Provider::LocalWhisper => "Local Whisper",
        Provider::LocalStreaming => "Local streaming",
        Provider::DeepgramThenParakeet => "Deepgram with Parakeet backup",
        Provider::DeepgramThenWhisper => "Deepgram with Whisper backup",
    }
}

fn provider(target: Target, default_local: LocalEngine) -> Provider {
    match target {
        Target::Local => Provider::local(default_local),
        Target::Parakeet => Provider::LocalParakeet,
        Target::Whisper => Provider::LocalWhisper,
        Target::Deepgram => Provider::Deepgram,
        Target::Backup => Provider::backup(default_local),
        Target::Streaming => Provider::LocalStreaming,
    }
}

/// The engine a command would switch to, so the worker can probe the local
/// engine that choice needs before the result reaches the UI.
pub fn target(
    command: Command,
    previous: Option<&Provider>,
    default_local: LocalEngine,
) -> Option<Provider> {
    match command {
        Command::Which => None,
        Command::Use(target) => Some(provider(target, default_local)),
        Command::Undo => previous.cloned(),
    }
}

/// Decide what a command does, given the saved engine, the engine before the
/// last voice switch, the default local engine, the Offline-all policy and
/// fresh probes of the target's local engine and the cloud key.
pub fn decide(
    command: Command,
    current: Option<&Provider>,
    previous: Option<&Provider>,
    default_local: LocalEngine,
    offline_all: bool,
    local: &Result<(), String>,
    cloud_key: &Result<(), String>,
) -> Decision {
    let current_label = current.map(label).unwrap_or("the current setting");
    let Some(target) = target(command, previous, default_local) else {
        return Decision::Report(match command {
            // Offline-all overrides the saved engine for every dictation.
            Command::Which if offline_all && current == Some(&Provider::LocalStreaming) => {
                "Using Local streaming · Offline-all is on".into()
            }
            Command::Which if offline_all => format!(
                "Using {} · Offline-all is on",
                current
                    .and_then(Provider::local_engine)
                    .unwrap_or(default_local)
                    .label()
            ),
            Command::Which => format!("Using {current_label}"),
            _ => "Nothing to undo".into(),
        });
    };
    switch(target, current, offline_all, local, cloud_key)
}

/// Decide a switch to `target`, however it was asked for: by voice or by the
/// chord (`crate::engine_hotkey`). The same rules hold for both.
pub fn switch(
    target: Provider,
    current: Option<&Provider>,
    offline_all: bool,
    local: &Result<(), String>,
    cloud_key: &Result<(), String>,
) -> Decision {
    let current_label = current.map(label).unwrap_or("the current setting");
    if current == Some(&target) {
        return Decision::Report(format!("Already using {}", label(&target)));
    }
    if target.uses_cloud() && offline_all {
        return Decision::Refuse(format!(
            "Offline-all is on — switch to {} from the menu; staying on {current_label}",
            label(&target)
        ));
    }
    if matches!(target, Provider::Deepgram)
        && let Err(reason) = cloud_key
    {
        return Decision::Refuse(format!(
            "{reason} — add a Deepgram key first; staying on {current_label}"
        ));
    }
    // `local` probes the engine the target needs: the streaming engine for
    // Local streaming, otherwise its batch engine.
    if (target.local_engine().is_some() || target == Provider::LocalStreaming)
        && let Err(reason) = local
    {
        return Decision::Refuse(format!("{reason} — staying on {current_label}"));
    }
    Decision::Switch {
        message: format!("Switched to {} · next dictation", label(&target)),
        to: target,
    }
}

/// Everything a switch to `target` must pass before it is saved: the local
/// engine it needs is loaded and takes `language`, and cloud-only has a key.
/// `target` is `None` for a command that names no engine.
pub async fn probe(
    target: Option<&Provider>,
    settings: Option<&crate::speech::Settings>,
    language: &str,
    cloud_key: impl FnOnce() -> Result<(), String>,
) -> (Result<(), String>, Result<(), String>) {
    let local = match (target.and_then(Provider::local_engine), settings) {
        // Switching to streaming needs it loaded and warm.
        _ if target == Some(&Provider::LocalStreaming) => {
            crate::local_streaming::Endpoint::shared()
                .switch_probe(language)
                .await
        }
        (None, _) => Ok(()),
        (Some(_), None) => Err("Speech settings are invalid".to_string()),
        (Some(engine), Some(settings)) => probe_local(settings, engine, language).await,
    };
    let cloud = if target == Some(&Provider::Deepgram) {
        cloud_key()
    } else {
        Ok(())
    };
    (local, cloud)
}

/// Probe the local engine a switch would land on, in the profile's
/// language, so the switch is refused rather than saved when that engine
/// could not take the next dictation.
pub async fn probe_local(
    settings: &crate::speech::Settings,
    engine: LocalEngine,
    language: &str,
) -> Result<(), String> {
    // The saved language, as the next dictation will use it: Parakeet is
    // English only, and a Whisper model may lack the language.
    settings
        .local_transcriber(engine)?
        .prepare(language, std::time::Duration::from_secs(2))
        .await
        .map(|_| ())
}
