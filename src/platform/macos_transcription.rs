//! Native Transcription menu (#101): one checked engine choice, the explicit
//! Parakeet model install, and the local models' licenses.
use crate::speech::EngineProfile;
use muda::{CheckMenuItem, MenuItem, PredefinedMenuItem, Submenu};

pub enum Action {
    Choose(EngineProfile),
    InstallParakeet,
}

pub struct TranscriptionMenu {
    pub menu: Submenu,
    items: Vec<(EngineProfile, CheckMenuItem, bool)>,
    install: MenuItem,
}

const INSTALL: &str = "transcription:install-parakeet";

/// The local models' licenses, shown in the menu as the attribution CC-BY-4.0
/// requires. NOTICE in the bundle has the full text.
pub const LICENSES: [&str; 6] = [
    "Parakeet Unified 0.6B (English) · NVIDIA · CC-BY-4.0",
    "Nemotron 3.5 ASR Streaming 0.6B (local streaming) · NVIDIA · OpenMDW-1.1",
    "Silero VAD · Silero Team · MIT",
    "FluidAudio runtime · Apache-2.0",
    "Whisper base.en · OpenAI · MIT",
    "Full notices: Murmur.app/Contents/Resources/NOTICE",
];

impl TranscriptionMenu {
    pub fn new() -> Result<Self, String> {
        let menu = Submenu::with_id("transcription_menu", "Transcription", true);
        menu.append(&PredefinedMenuItem::separator())
            .map_err(|e| e.to_string())?;
        let install = MenuItem::with_id(INSTALL, "Install Parakeet model…", true, None);
        menu.append(&install).map_err(|e| e.to_string())?;
        let licenses = Submenu::new("Local model licenses", true);
        for line in LICENSES {
            licenses
                .append(&MenuItem::new(line, false, None))
                .map_err(|e| e.to_string())?;
        }
        menu.append(&licenses).map_err(|e| e.to_string())?;
        Ok(Self {
            menu,
            items: Vec::new(),
            install,
        })
    }

    /// Show `title` and check the saved choice (none when settings are invalid).
    pub fn refresh(&self, selected: Option<&EngineProfile>, title: &str) {
        if self.menu.text() != title {
            self.menu.set_text(title);
        }
        for (profile, item, _) in &self.items {
            let checked = selected == Some(profile);
            if item.is_checked() != checked {
                item.set_checked(checked);
            }
        }
    }

    /// Choices and installs wait for an idle dictation.
    pub fn set_enabled(&self, enabled: bool) {
        for (_, item, ready) in &self.items {
            item.set_enabled(enabled && *ready);
        }
        self.install.set_enabled(enabled);
    }

    pub fn set_install_text(&self, text: &str) {
        self.install.set_text(text);
    }

    pub fn handle(&self, id: &str) -> Option<Action> {
        if id == INSTALL {
            return Some(Action::InstallParakeet);
        }
        self.items
            .iter()
            .find(|(_, item, ready)| *ready && item.id().as_ref() == id)
            .map(|(profile, _, _)| Action::Choose(profile.clone()))
    }

    pub fn set_availability(&mut self, availability: &[(EngineProfile, Result<(), String>)]) {
        if !self
            .items
            .iter()
            .map(|(profile, _, _)| profile)
            .eq(availability.iter().map(|(profile, _)| profile))
        {
            for (_, item, _) in self.items.drain(..) {
                let _ = self.menu.remove(&item);
            }
            for (index, (profile, _)) in availability.iter().enumerate() {
                let model_id = profile.model.as_ref().map_or_else(String::new, |model| {
                    format!(":{}:{}", model.name, model.sha256)
                });
                let item = CheckMenuItem::with_id(
                    format!("transcription:profile:{:?}{model_id}", profile.provider),
                    profile.label(),
                    false,
                    false,
                    None,
                );
                if self.menu.insert(&item, index).is_ok() {
                    self.items.push((profile.clone(), item, false));
                }
            }
        }
        for (profile, item, ready) in &mut self.items {
            if let Some((_, status)) = availability.iter().find(|(choice, _)| choice == profile) {
                *ready = status.is_ok();
                let title = match status {
                    Ok(()) => profile.label(),
                    Err(reason) => format!(
                        "{} · {}",
                        profile.label(),
                        crate::indicator::shorten(reason)
                    ),
                };
                if item.text() != title {
                    item.set_text(title);
                }
            }
        }
    }
}
