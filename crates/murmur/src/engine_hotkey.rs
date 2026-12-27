//! Silent engine switching: a chord that cycles the ready transcription
//! engines, for when speaking a command would be heard.
//!
//! The chord only moves a candidate. The candidate is applied when its notice
//! goes away, through the same readiness checks as a spoken command, so a
//! chord cannot land on an engine that cannot transcribe. Nothing here can
//! start a dictation.
use crate::engine_command::label;
use crate::speech::{LocalEngine, Provider};
use std::path::Path;

/// How long a candidate stays on screen before it is applied. Each press
/// restarts it.
pub const COMMIT_MS: u64 = 1500;

/// The keys that cycle engines. Never Control: holding it starts a dictation,
/// so a chord with Control in it would race the recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chord {
    letter: char,
    pub option: bool,
    pub shift: bool,
    pub command: bool,
}

impl Default for Chord {
    fn default() -> Self {
        "option+shift+m"
            .parse()
            .expect("the default chord is valid")
    }
}

impl std::str::FromStr for Chord {
    type Err = String;
    fn from_str(text: &str) -> Result<Self, String> {
        const SHAPE: &str = "the engine shortcut must be a letter with two or more of option, shift and command, such as option+shift+m";
        let (mut letter, mut option, mut shift, mut command) = (None, false, false, false);
        for part in text.split('+') {
            match part.trim().to_ascii_lowercase().as_str() {
                "option" | "alt" => option = true,
                "shift" => shift = true,
                "command" | "cmd" => command = true,
                "control" | "ctrl" => {
                    return Err(
                        "the engine shortcut cannot use Control: holding it starts a dictation"
                            .into(),
                    );
                }
                key => match key.as_bytes() {
                    [key] if key.is_ascii_lowercase() && letter.is_none() => {
                        letter = Some(char::from(*key))
                    }
                    _ => return Err(SHAPE.into()),
                },
            }
        }
        let letter = letter.ok_or(SHAPE)?;
        // One modifier alone types a character or is an app's own shortcut.
        if usize::from(option) + usize::from(shift) + usize::from(command) < 2 {
            return Err(SHAPE.into());
        }
        Ok(Self {
            letter,
            option,
            shift,
            command,
        })
    }
}

impl Chord {
    /// The macOS virtual key code, by position on a US keyboard.
    pub fn key_code(&self) -> u32 {
        const CODES: [u32; 26] = [
            0, 11, 8, 2, 14, 3, 5, 4, 34, 38, 40, 37, 46, 45, 31, 35, 12, 15, 1, 17, 32, 9, 13, 7,
            16, 6,
        ];
        CODES[usize::from(self.letter as u8 - b'a')]
    }
}

/// What is known about each engine without loading a model or opening the
/// microphone. The reason is short enough for a menu item.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Availability {
    /// `None` until a key lookup has been made: the menu must not read the
    /// Keychain on a timer.
    pub cloud: Option<Result<(), String>>,
    pub parakeet: Option<Result<(), String>>,
    pub streaming: Option<Result<(), String>>,
    pub whisper: Option<Result<(), String>>,
}

impl Availability {
    /// Why `provider` cannot be chosen now, if that is known.
    pub fn blocked(&self, provider: &Provider) -> Option<&str> {
        let known = match provider {
            Provider::Deepgram => &self.cloud,
            Provider::LocalParakeet => &self.parakeet,
            Provider::LocalWhisper => &self.whisper,
            Provider::LocalStreaming => &self.streaming,
            // Backup runs on its local engine when there is no key.
            Provider::DeepgramThenParakeet => &self.parakeet,
            Provider::DeepgramThenWhisper => &self.whisper,
        };
        known.as_ref()?.as_ref().err().map(String::as_str)
    }

    /// Whether `provider` is known to be ready.
    fn ready(&self, provider: &Provider) -> bool {
        // A backup with no key at all would never reach the cloud; offering
        // it beside its own local engine would be the same choice twice.
        let needs_key = matches!(
            provider,
            Provider::DeepgramThenParakeet | Provider::DeepgramThenWhisper
        );
        let local = match provider {
            Provider::Deepgram => &self.cloud,
            Provider::LocalStreaming => &self.streaming,
            Provider::LocalParakeet | Provider::DeepgramThenParakeet => &self.parakeet,
            Provider::LocalWhisper | Provider::DeepgramThenWhisper => &self.whisper,
        };
        matches!(local, Some(Ok(()))) && (!needs_key || matches!(self.cloud, Some(Ok(()))))
    }

    /// A later look. One that did not look for a key keeps a key already
    /// found, but not a missing one: it may have been added since, and the
    /// menu entry must not stay disabled for want of another look.
    pub fn update(&mut self, newer: Availability) {
        let found = self.cloud.take().filter(Result::is_ok);
        let cloud = newer.cloud.clone().or(found);
        *self = Availability { cloud, ..newer };
    }
}

/// The menu text for an engine, with the reason it cannot be chosen.
pub fn menu_label(provider: &Provider, blocked: Option<&str>) -> String {
    match blocked {
        Some(reason) => format!("{} — {reason}", label(provider)),
        None => label(provider).into(),
    }
}

/// The engine shown beside "Recording".
pub fn tag(provider: &Provider, default_local: LocalEngine, offline_all: bool) -> &'static str {
    let local = |engine| match engine {
        LocalEngine::Parakeet => "⌂ Parakeet",
        LocalEngine::Whisper => "⌂ Whisper",
    };
    match provider {
        Provider::LocalStreaming => "⌂ Streaming",
        // Offline-all runs the local engine whatever is saved.
        _ if offline_all => local(provider.local_engine().unwrap_or(default_local)),
        Provider::Deepgram => "☁︎ Nova-3",
        Provider::LocalParakeet => local(LocalEngine::Parakeet),
        Provider::LocalWhisper => local(LocalEngine::Whisper),
        Provider::DeepgramThenParakeet | Provider::DeepgramThenWhisper => "☁︎→⌂",
    }
}

/// The candidate a run of presses has reached.
#[derive(Debug, Default)]
pub struct Switcher {
    /// Presses waiting for the first look at which engines are ready.
    waiting: usize,
    candidate: Option<(Provider, u64)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Press {
    /// Find out which engines are ready, then call [`Switcher::checked`].
    Check,
    /// Already checking; the press is counted.
    Wait,
    /// Show this; the candidate is applied when its time is up.
    Show(String),
    Nothing(String),
}

impl Switcher {
    /// The chord was pressed. A press with no candidate on screen starts a
    /// new run, so it looks again rather than trusting an old answer.
    pub fn press(
        &mut self,
        current: Option<&Provider>,
        ready: &Availability,
        offline_all: bool,
        now: u64,
    ) -> Press {
        if self.candidate.is_some() {
            return self.advance(1, current, ready, offline_all, now);
        }
        self.waiting += 1;
        if self.waiting == 1 {
            Press::Check
        } else {
            Press::Wait
        }
    }

    /// The look [`Press::Check`] asked for has finished. `None` when the run
    /// was cancelled meanwhile.
    pub fn checked(
        &mut self,
        current: Option<&Provider>,
        ready: &Availability,
        offline_all: bool,
        now: u64,
    ) -> Option<Press> {
        let presses = std::mem::take(&mut self.waiting);
        (presses > 0).then(|| self.advance(presses, current, ready, offline_all, now))
    }

    fn advance(
        &mut self,
        presses: usize,
        current: Option<&Provider>,
        ready: &Availability,
        offline_all: bool,
        now: u64,
    ) -> Press {
        let at = self.candidate.take().map(|(provider, _)| provider);
        let at = at.as_ref().or(current);
        let start = at
            .and_then(|at| Provider::ALL.iter().position(|p| p == at))
            .map_or(0, |index| index + 1);
        // From the engine after this one, round to this one: always a stop,
        // so a run can come back to the engine it started from.
        let stops: Vec<&Provider> = (0..Provider::ALL.len())
            .map(|step| &Provider::ALL[(start + step) % Provider::ALL.len()])
            .filter(|p| Some(*p) == current || (ready.ready(p) && !(offline_all && p.uses_cloud())))
            .collect();
        if stops.iter().all(|p| Some(*p) == current) {
            return Press::Nothing(match current {
                Some(current) => format!("No other engine is ready · {}", label(current)),
                None => "No engine is ready".into(),
            });
        }
        let next = stops[(presses - 1) % stops.len()].clone();
        let text = label(&next).to_string();
        self.candidate = Some((next, now + COMMIT_MS));
        Press::Show(text)
    }

    /// The candidate, once its notice has run out.
    pub fn due(&mut self, now: u64) -> Option<Provider> {
        let (_, at) = self.candidate.as_ref()?;
        if now < *at {
            return None;
        }
        self.candidate.take().map(|(provider, _)| provider)
    }

    /// A dictation or another choice came first: change nothing.
    pub fn cancel(&mut self) {
        *self = Self::default();
    }
}

/// Whether the speech helper's store at `root` has `model`: a selected
/// revision with its completion marker. The helper checks the files
/// themselves when it loads them.
pub fn model_installed(root: &Path, model: &str) -> bool {
    let model = root.join(model);
    std::fs::read_to_string(model.join("selected")).is_ok_and(|revision| {
        let revision = revision.trim();
        !revision.is_empty()
            && !revision.contains(['/', '\\'])
            && model
                .join(revision)
                .join(".fotw-speechd-complete.json")
                .is_file()
    })
}

/// Look at the local engines without loading a model: is the helper bundled,
/// is the model installed, does Whisper answer, does it speak `language`.
pub async fn check_local(
    helper: bool,
    models: Option<&Path>,
    whisper: Option<&str>,
    language: &str,
) -> Availability {
    let helper_model = |engines: &[&str]| {
        if !helper {
            return Err("not in this build".to_string());
        }
        match models {
            Some(root) if engines.iter().all(|m| model_installed(root, m)) => Ok(()),
            _ => Err("model not installed".to_string()),
        }
    };
    let parakeet = helper_model(&[
        crate::local_parakeet::ASR_ENGINE,
        crate::local_parakeet::VAD_ENGINE,
    ])
    .and_then(|()| {
        if language == "en" {
            Ok(())
        } else {
            Err("English only".into())
        }
    });
    let whisper = match whisper.map(crate::local_stt::LocalEndpoint::new) {
        Some(Ok(endpoint)) => {
            crate::local_stt::prepare(&endpoint, language, std::time::Duration::from_secs(1))
                .await
                .map(|_| ())
                .map_err(|_| "engine not running".to_string())
        }
        _ => Err("not set up".into()),
    };
    Availability {
        cloud: None,
        parakeet: Some(parakeet),
        streaming: Some(helper_model(&[crate::local_streaming::ENGINE])),
        whisper: Some(whisper),
    }
}
