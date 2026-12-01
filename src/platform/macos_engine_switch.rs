//! Readiness checks and managed Whisper model transitions run off the UI thread.
use crate::speech::{EngineProfile, LocalEngine, Provider, Settings, WhisperModel};
use crate::vocabulary::{Profile, ProfileFile};
use serde::Deserialize;
use std::{collections::BTreeMap, path::PathBuf, process::Command};

#[derive(Default)]
pub struct Availability {
    pub choices: Vec<(EngineProfile, Result<(), String>)>,
    pub active_whisper: Option<WhisperModel>,
}

pub enum Choice {
    Profile(EngineProfile),
    NamedModel(&'static str),
}

impl Choice {
    pub fn label(&self) -> String {
        match self {
            Self::Profile(profile) => profile.label(),
            Self::NamedModel(name) => format!("Local Whisper · {name}"),
        }
    }
}

#[derive(Default, Deserialize)]
struct Catalog {
    models: BTreeMap<String, InstalledModel>,
    runtime: Runtime,
}

#[derive(Deserialize)]
struct InstalledModel {
    sha256: String,
    languages: Vec<String>,
}

#[derive(Default, Deserialize)]
struct Runtime {
    #[serde(default)]
    url: Option<String>,
    murmur_capabilities: Option<Binding>,
}

#[derive(Deserialize)]
struct Binding {
    model_sha256: String,
}

fn helper(args: &[&str]) -> Result<serde_json::Value, String> {
    let executable = std::env::current_exe().map_err(|_| "Cannot locate Murmur")?;
    let script = crate::login_item::app_bundle(&executable)
        .map(|bundle| bundle.join("Contents/Resources/local-whisper.py"))
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/local-whisper.py")
        });
    let output = Command::new("/usr/bin/env")
        .arg("python3")
        .arg("-B")
        .arg(script)
        .args(["--app", "murmur"])
        .args(args)
        .output()
        .map_err(|_| "Cannot run the managed Whisper helper")?;
    let response: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| "Managed Whisper requires Python 3 and the runtime helper")?;
    if !output.status.success() {
        return Err(response["error"]
            .as_str()
            .unwrap_or("Managed Whisper failed")
            .into());
    }
    Ok(response)
}

fn catalog() -> Catalog {
    let installed = Settings::path()
        .ok()
        .and_then(|path| Some(path.parent()?.parent()?.join("murmur/local-whisper/models")));
    if !installed.is_some_and(|models| models.is_dir()) {
        return Catalog::default();
    }
    helper(&["models"])
        .and_then(|value| serde_json::from_value(value).map_err(|error| error.to_string()))
        .unwrap_or_default()
}

impl Catalog {
    fn current(&self, settings: &Settings) -> Option<WhisperModel> {
        if reqwest::Url::parse(self.runtime.url.as_deref()?).ok()?
            != reqwest::Url::parse(&settings.local_endpoint).ok()?
        {
            return None;
        }
        let sha = &self.runtime.murmur_capabilities.as_ref()?.model_sha256;
        Some(WhisperModel {
            name: self
                .models
                .iter()
                .find(|(_, model)| &model.sha256 == sha)
                .map_or("Whisper", |(name, _)| name)
                .into(),
            sha256: sha.clone(),
        })
    }

    fn choices(&self, settings: &Settings) -> Vec<EngineProfile> {
        let mut choices = Vec::new();
        for provider in Provider::ALL {
            let saved = settings.profile(provider.clone());
            choices.push(saved.clone());
            if provider == Provider::LocalWhisper {
                for (name, model) in &self.models {
                    let choice = EngineProfile {
                        provider: provider.clone(),
                        model: Some(WhisperModel {
                            name: name.clone(),
                            sha256: model.sha256.clone(),
                        }),
                    };
                    if saved != choice {
                        choices.push(choice);
                    }
                }
            }
        }
        choices
    }
}

fn language() -> Result<String, String> {
    Ok(Profile::load(&Profile::path()?)?.language)
}

async fn check(settings: &Settings, provider: &Provider, language: &str) -> Result<(), String> {
    let cloud = if provider.uses_cloud() {
        crate::config::load()
            .map(|_| ())
            .and_then(|_| crate::language::validate_deepgram(language))
    } else {
        Ok(())
    };
    cloud.clone()?;
    let local = if *provider == Provider::LocalStreaming {
        crate::local_streaming::Endpoint::shared()
            .switch_probe(language)
            .await
    } else if let Some(engine) = provider.local_engine() {
        crate::engine_command::probe_local(settings, engine, language).await
    } else {
        Ok(())
    };
    crate::engine_command::require_ready(provider, &local, &cloud)
}

async fn speechd_choices(language: &str) -> (Result<(), String>, Result<(), String>) {
    use crate::local_parakeet::{ASR_ENGINE, VAD_ENGINE};
    use crate::local_streaming::ENGINE as STREAMING;
    let check = async {
        let client =
            crate::speechd::Helper::shared()
                .client()
                .await
                .map_err(|error| match error {
                    crate::speechd::StartError::Unavailable(reason)
                    | crate::speechd::StartError::Failed(reason) => reason,
                })?;
        let capabilities = client
            .capabilities()
            .ok_or("Local speech helper is stopped")?;
        let root = crate::speechd::models_root()?;
        let engine = |id| {
            capabilities
                .engine(id)
                .ok_or_else(|| format!("Local speech helper does not offer {id}"))
        };
        let installed = |id| {
            let info = engine(id)?;
            let model = info
                .model
                .as_ref()
                .ok_or_else(|| format!("No installed model for {id}"))?;
            let dir = root.join(&model.id);
            // The handshake may predate an explicit install. The selected
            // revision and completion marker can be checked without loading.
            let selected = std::fs::read_to_string(dir.join("selected")).unwrap_or_default();
            if selected.trim() == model.revision
                && dir
                    .join(&model.revision)
                    .join(".fotw-speechd-complete.json")
                    .is_file()
            {
                Ok(info)
            } else {
                Err(format!("Model for {id} is unavailable"))
            }
        };
        let parakeet = if language == "en" {
            installed(ASR_ENGINE)
                .and_then(|_| installed(VAD_ENGINE))
                .map(|_| ())
        } else {
            Err("Local Parakeet supports English only".into())
        };
        let base = language.split('-').next().unwrap_or(language);
        let streaming = installed(STREAMING).and_then(|info| {
            if matches!(language, "auto" | "multi")
                || info
                    .languages
                    .iter()
                    .any(|code| code == language || code == base)
            {
                Ok(())
            } else {
                Err("Local streaming does not support the selected language".into())
            }
        });
        Ok::<_, String>((parakeet, streaming))
    };
    match check.await {
        Ok(choices) => choices,
        Err(error) => (Err(error.clone()), Err(error)),
    }
}

pub fn availability(settings: &Settings, offline_all: bool) -> Availability {
    let catalog = catalog();
    let active = catalog.current(settings);
    let choices = catalog.choices(settings);
    let cloud = if offline_all {
        Err("Offline-all is on · turn it off in Text cleanup to use cloud".into())
    } else {
        crate::config::load().map(|_| ())
    };
    let checks = language().and_then(|language| {
        let checks = crate::capture::block_on_detached(async {
            tokio::join!(
                async {
                    cloud
                        .clone()
                        .and_then(|_| crate::language::validate_deepgram(&language))
                },
                crate::engine_command::probe_local(settings, LocalEngine::Whisper, &language),
                speechd_choices(&language),
            )
        })?;
        Ok((language, checks))
    });
    let choices = choices
        .into_iter()
        .map(|choice| {
            let ready = match &checks {
                Err(error) => Err(error.clone()),
                Ok((language, (cloud, whisper, (parakeet, streaming)))) => match &choice.provider {
                    Provider::Deepgram => cloud.clone(),
                    Provider::LocalStreaming => streaming.clone(),
                    Provider::LocalParakeet => parakeet.clone(),
                    Provider::DeepgramThenParakeet => cloud.clone().and(parakeet.clone()),
                    Provider::DeepgramThenWhisper => cloud.clone().and(whisper.clone()),
                    Provider::LocalWhisper
                        if choice.model != settings.whisper_model && choice.model.is_some() =>
                    {
                        let model = choice.model.as_ref().unwrap();
                        let installed = catalog.models.get(&model.name);
                        if active.is_none() {
                            Err("Managed Whisper is stopped".into())
                        } else if installed.is_some_and(|model| model.languages.contains(language))
                        {
                            Ok(())
                        } else {
                            Err("Model does not support the selected language".into())
                        }
                    }
                    Provider::LocalWhisper => whisper.clone(),
                },
            };
            (choice, ready)
        })
        .collect();
    Availability {
        choices,
        active_whisper: active,
    }
}

pub fn switch(
    selection: &mut crate::speech::Selection,
    path: &std::path::Path,
    choice: Choice,
    menu: bool,
) -> Result<Option<EngineProfile>, String> {
    let policy =
        crate::cleanup_config::NetworkPolicy::load(&crate::cleanup_config::NetworkPolicy::path()?)?;
    if let Choice::Profile(profile) = &choice {
        crate::engine_command::allow_switch(&profile.provider, policy.offline_all && !menu)?;
    }
    let lang = language()?;
    let mut settings = selection.settings().cloned().unwrap_or_default();
    let catalog = catalog();
    let choice = match choice {
        Choice::Profile(profile) => profile,
        Choice::NamedModel(name) => {
            let (name, model) = catalog
                .models
                .get_key_value(name)
                .or_else(|| match name {
                    "turbo" => catalog.models.get_key_value("large-v3-turbo"),
                    "base" => catalog.models.get_key_value("base.en"),
                    _ => None,
                })
                .ok_or_else(|| format!("Whisper model {name} is unavailable"))?;
            EngineProfile {
                provider: Provider::LocalWhisper,
                model: Some(WhisperModel {
                    name: name.clone(),
                    sha256: model.sha256.clone(),
                }),
            }
        }
    };
    let active = catalog.current(&settings);
    let mut before = selection
        .provider()
        .map(|provider| settings.profile(provider.clone()));
    if let Some(profile) = &mut before
        && profile.provider.local_engine() == Some(LocalEngine::Whisper)
        && profile.model.is_none()
    {
        profile.model = active.clone();
    }
    let original_model = settings.whisper_model.clone();
    settings.select(choice.provider.clone());
    if let Some(model) = &choice.model {
        settings.whisper_model = Some(model.clone());
    }
    settings.engine_profiles = catalog.choices(&settings);
    let port = reqwest::Url::parse(&settings.local_endpoint)
        .ok()
        .and_then(|url| url.port_or_known_default())
        .ok_or("Invalid Local Whisper port")?
        .to_string();
    let mut rollback = None;
    if let Some(model) = &choice.model
        && (original_model.as_ref() != Some(model)
            || active
                .as_ref()
                .is_some_and(|active| active.sha256 != model.sha256))
    {
        let previous = helper(&[
            "switch-model",
            &model.sha256,
            "--port",
            &port,
            "--language",
            &lang,
        ])?;
        rollback = previous["previous"]
            .as_str()
            .filter(|sha| *sha != model.sha256)
            .map(str::to_owned);
    }
    let result = selection.commit_when_ready(settings, path, |candidate| {
        crate::capture::block_on_detached(check(candidate, &choice.provider, &lang))?
    });
    if let Err(error) = result {
        if let Some(sha) = rollback {
            helper(&["switch-model", &sha, "--port", &port]).map_err(|rollback| {
                format!("{error} · previous Whisper model could not restart: {rollback}")
            })?;
        }
        return Err(error);
    }
    Ok(before)
}
