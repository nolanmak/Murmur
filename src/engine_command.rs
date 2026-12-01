//! Spoken engine switching (#96).
//!
//! A command is the *whole* utterance: the wake word "Murmur" followed by one
//! known phrase, ignoring case and punctuation. Anything else, including the
//! same phrase inside a longer sentence, is ordinary dictation. A recognized
//! command is never inserted, and a switch is refused rather than landing on an
//! engine that cannot transcribe.
//!
//! Two local engines exist (#101). "Local" and "backup" mean the default local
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
    /// Local streaming dictation (#100).
    Streaming,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Use(Target),
    Model(&'static str),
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

/// Resolve command phrases with the same whole-cue matcher as vocabulary snippets.
pub fn parse(raw: &str) -> Option<Command> {
    use crate::vocabulary::{Profile, Snippet};
    const PHRASES: &[(&str, Command)] = &[
        ("use local", Command::Use(Target::Local)),
        ("switch to local", Command::Use(Target::Local)),
        ("go local", Command::Use(Target::Local)),
        ("use parakeet", Command::Use(Target::Parakeet)),
        ("switch to parakeet", Command::Use(Target::Parakeet)),
        ("use local parakeet", Command::Use(Target::Parakeet)),
        ("use whisper", Command::Use(Target::Whisper)),
        ("switch to whisper", Command::Use(Target::Whisper)),
        ("use local whisper", Command::Use(Target::Whisper)),
        ("use streaming", Command::Use(Target::Streaming)),
        ("switch to streaming", Command::Use(Target::Streaming)),
        ("use local streaming", Command::Use(Target::Streaming)),
        ("use deepgram", Command::Use(Target::Deepgram)),
        ("use deep gram", Command::Use(Target::Deepgram)),
        ("use cloud", Command::Use(Target::Deepgram)),
        ("switch to cloud", Command::Use(Target::Deepgram)),
        ("switch to deepgram", Command::Use(Target::Deepgram)),
        ("use backup", Command::Use(Target::Backup)),
        ("switch to backup", Command::Use(Target::Backup)),
        ("use cloud with backup", Command::Use(Target::Backup)),
        (
            "use deepgram with local backup",
            Command::Use(Target::Backup),
        ),
        ("use deepgram with backup", Command::Use(Target::Backup)),
        ("use turbo", Command::Model("turbo")),
        ("use base", Command::Model("base")),
        ("undo", Command::Undo),
        ("switch back", Command::Undo),
        ("go back", Command::Undo),
        ("which engine", Command::Which),
        ("what engine", Command::Which),
        ("which model", Command::Which),
        ("what model", Command::Which),
    ];
    static CUES: std::sync::OnceLock<Profile> = std::sync::OnceLock::new();
    let raw = raw.trim();
    let (wake, phrase) = raw.split_once(char::is_whitespace)?;
    if !wake
        .strip_suffix([',', '.'])
        .unwrap_or(wake)
        .eq_ignore_ascii_case("murmur")
    {
        return None;
    }
    let phrase = phrase.trim_start();
    let phrase = phrase.trim_end_matches([',', '.', '!', '?']);
    let cues = CUES.get_or_init(|| Profile {
        snippets: PHRASES
            .iter()
            .enumerate()
            .map(|(index, (name, _))| Snippet {
                name: (*name).into(),
                text: index.to_string(),
            })
            .collect(),
        ..Profile::default()
    });
    let index = cues
        .snippet(&format!("insert snippet {phrase}"))?
        .parse::<usize>()
        .ok()?;
    Some(PHRASES[index].1)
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
        Command::Model(_) => Some(Provider::LocalWhisper),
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
    if current == Some(&target) {
        return Decision::Report(format!("Already using {}", label(&target)));
    }
    if let Err(reason) =
        allow_switch(&target, offline_all).and_then(|_| require_ready(&target, local, cloud_key))
    {
        return Decision::Refuse(format!("{reason} — staying on {current_label}"));
    }
    Decision::Switch {
        message: format!("Switched to {} · next dictation", label(&target)),
        to: target,
    }
}

pub fn allow_switch(target: &Provider, offline_all: bool) -> Result<(), String> {
    if target.uses_cloud() && offline_all {
        return Err(format!(
            "Offline-all is on · select {} from the Transcription menu",
            label(target)
        ));
    }
    Ok(())
}

pub fn require_ready(
    target: &Provider,
    local: &Result<(), String>,
    cloud: &Result<(), String>,
) -> Result<(), String> {
    if target.uses_cloud() {
        cloud.clone()?;
    }
    if target.local_engine().is_some() || *target == Provider::LocalStreaming {
        local.clone()?;
    }
    Ok(())
}

/// Probe the local engine a spoken switch would land on, in the profile's
/// language, so the switch is refused rather than saved when that engine
/// could not take the next dictation.
pub async fn probe_local(
    settings: &crate::speech::Settings,
    engine: LocalEngine,
    language: &str,
) -> Result<(), String> {
    let prepared = settings
        .local_transcriber(engine)?
        .prepare(language, std::time::Duration::from_secs(2))
        .await
        .map_err(|error| {
            if error.starts_with("Local Whisper is not ready;") {
                "Local Whisper is not ready (engine stopped)".into()
            } else {
                error
            }
        })?;
    if let crate::local_stt::LocalTranscriber::Whisper(endpoint) = prepared
        && endpoint.model_sha256().is_none()
    {
        return Err("Whisper health check cannot verify its loaded model".into());
    }
    Ok(())
}

/// A preview advances from the selected profile and wraps at the last ready one.
pub fn next_ready(
    ready: &[&crate::speech::EngineProfile],
    current: Option<&crate::speech::EngineProfile>,
) -> Option<crate::speech::EngineProfile> {
    let after = ready
        .iter()
        .position(|profile| Some(*profile) == current)
        .map_or(0, |index| index + 1);
    ready
        .get(after)
        .or_else(|| ready.first())
        .map(|profile| (**profile).clone())
}
