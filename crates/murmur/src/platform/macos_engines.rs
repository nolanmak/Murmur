//! The engine shortcut's side of the shell: the hot key, and the looks at each
//! engine that decide what it and the menu offer. Every look runs on its own
//! thread; the shell's pump only collects the answers.
use super::macos_hotkey::HotKey;
use crate::engine_command::{Decision, switch};
use crate::engine_hotkey::{Availability, Press, Switcher, check_local};
use crate::speech::{Provider, Selection, Settings};
use crate::vocabulary::ProfileFile as _;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How often the menu looks at the local engines again.
const LOOK_EVERY: Duration = Duration::from_secs(30);

pub enum Step {
    Show(String),
    Decide(Decision),
}

enum Answer {
    Looked {
        known: Availability,
        /// For a press of the shortcut, not the menu's timer.
        pressed: bool,
    },
    Probed {
        from: Option<Provider>,
        to: Provider,
        local: Result<(), String>,
        cloud: Result<(), String>,
    },
}

pub struct Engines {
    _hotkey: Option<HotKey>,
    presses: mpsc::Receiver<()>,
    problem: Option<String>,
    switcher: Switcher,
    known: Availability,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
    looked: Option<Instant>,
}

/// The saved dictation language, as the next dictation will use it.
fn language() -> Result<String, String> {
    crate::vocabulary::Profile::load(&crate::vocabulary::Profile::path()?).map(|p| p.language)
}

impl Engines {
    pub fn new(settings: Option<&Settings>) -> Self {
        let (press, presses) = mpsc::channel();
        let (sender, answers) = mpsc::channel();
        let chord = settings.map_or(Ok(Some(Default::default())), Settings::engine_chord);
        let (hotkey, problem) = match chord {
            Ok(None) => (None, None),
            Ok(Some(chord)) => match HotKey::register(&chord, press) {
                Ok(hotkey) => (Some(hotkey), None),
                Err(problem) => (None, Some(problem)),
            },
            Err(problem) => (None, Some(problem)),
        };
        Self {
            _hotkey: hotkey,
            presses,
            problem,
            switcher: Switcher::default(),
            known: Availability::default(),
            sender,
            answers,
            looked: None,
        }
    }

    pub fn known(&self) -> &Availability {
        &self.known
    }

    pub fn cancel(&mut self) {
        self.switcher.cancel();
    }

    /// Collect presses and answers. While `idle` is false a press does
    /// nothing: the utterance in flight keeps its engine and its indicator.
    pub fn poll(
        &mut self,
        speech: &Selection,
        offline_all: bool,
        idle: bool,
        now: u64,
    ) -> Vec<Step> {
        let mut steps = Vec::new();
        if let Some(problem) = self.problem.take() {
            steps.push(Step::Show(problem));
        }
        while self.presses.try_recv().is_ok() {
            if !idle {
                continue;
            }
            match self
                .switcher
                .press(speech.provider(), &self.known, offline_all, now)
            {
                Press::Check => self.look(speech, true),
                Press::Wait => {}
                Press::Show(text) | Press::Nothing(text) => steps.push(Step::Show(text)),
            }
        }
        while let Ok(answer) = self.answers.try_recv() {
            match answer {
                Answer::Looked { known, pressed } => {
                    self.known.update(known);
                    if pressed
                        && let Some(Press::Show(text) | Press::Nothing(text)) = self
                            .switcher
                            .checked(speech.provider(), &self.known, offline_all, now)
                    {
                        steps.push(Step::Show(text));
                    }
                }
                // A dictation or another choice came first.
                Answer::Probed { from, .. } if !idle || from.as_ref() != speech.provider() => {}
                Answer::Probed {
                    to, local, cloud, ..
                } => steps.push(Step::Decide(switch(
                    to,
                    speech.provider(),
                    offline_all,
                    &local,
                    &cloud,
                ))),
            }
        }
        if !idle {
            return steps;
        }
        if let Some(to) = self.switcher.due(now) {
            self.probe(speech, to);
        }
        if self.looked.is_none_or(|at| at.elapsed() >= LOOK_EVERY) {
            self.look(speech, false);
        }
        steps
    }

    fn look(&mut self, speech: &Selection, pressed: bool) {
        self.looked = Some(Instant::now());
        let whisper = speech.local_endpoint().map(str::to_owned);
        let sender = self.sender.clone();
        std::thread::spawn(move || {
            let helper = fotw_speechd_client::locate_helper().is_some();
            let models = crate::speechd::models_root().ok();
            // An unreadable profile stops dictation with its own message;
            // it says nothing about the engines.
            let language = language().unwrap_or_else(|_| "en".into());
            let mut known = crate::capture::block_on_detached(check_local(
                helper,
                models.as_deref(),
                whisper.as_deref(),
                &language,
            ))
            .unwrap_or_default();
            if pressed {
                known.cloud = Some(
                    crate::config::load()
                        .map(|_| ())
                        .map_err(|_| "no Deepgram key".into()),
                );
            }
            let _ = sender.send(Answer::Looked { known, pressed });
        });
    }

    /// The checks a spoken switch makes, before the candidate is saved.
    fn probe(&self, speech: &Selection, to: Provider) {
        let (settings, from) = (speech.settings().cloned(), speech.provider().cloned());
        let sender = self.sender.clone();
        std::thread::spawn(move || {
            let (local, cloud) = language()
                .and_then(|language| {
                    crate::capture::block_on_detached(crate::engine_command::probe(
                        Some(&to),
                        settings.as_ref(),
                        &language,
                        || crate::config::load().map(|_| ()),
                    ))
                })
                .unwrap_or_else(|error| (Err(error), Ok(())));
            let _ = sender.send(Answer::Probed {
                from,
                to,
                local,
                cloud,
            });
        });
    }
}
