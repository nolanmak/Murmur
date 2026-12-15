//! Read-only credential resolution. Dotenv is parsed, never sourced by a shell.
use fotw_secrets::{KeyStore, OsKeyStore, Provider, SecretKey, SecretString, SecretsError};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};
#[derive(Debug)]
pub struct Credentials {
    pub key: SecretString,
    pub source: &'static str,
}
pub fn resolve(
    vars: &HashMap<String, String>,
    path: Option<&Path>,
    fallback: impl FnOnce() -> Result<Option<String>, String>,
) -> Result<Credentials, String> {
    let process = vars
        .get("DEEPGRAM_API_KEY")
        .filter(|s| !s.trim().is_empty());
    if let Some(key) = process {
        return Ok(Credentials {
            key: SecretString::new(key.clone()),
            source: "environment",
        });
    }
    if let Some(path) = path {
        let mut entries = HashMap::new();
        for entry in dotenvy::from_path_iter(path)
            .map_err(|_| "Cannot read the configured .env file".to_string())?
        {
            let (k, v) = entry.map_err(|_| "Invalid .env syntax; values withheld".to_string())?;
            entries.insert(k, v);
        }
        if let Some(key) = entries
            .remove("DEEPGRAM_API_KEY")
            .filter(|s| !s.trim().is_empty())
        {
            return Ok(Credentials {
                key: SecretString::new(key),
                source: "dotenv",
            });
        }
    }
    match fallback()? {
        Some(key) if !key.trim().is_empty() => Ok(Credentials {
            key: SecretString::new(key),
            source: "Murmur Keychain",
        }),
        _ => Err("No Deepgram key. Configure DEEPGRAM_API_KEY or the app's Keychain key.".into()),
    }
}
/// [`resolve`] for either kind of process. Embedded in the recorder's app,
/// the keychain is the only source: the environment and `.env` are ignored
/// so dictation and the recorder can never use different keys
/// (docs/specs/MURMUR_MERGE.md D9).
pub fn resolve_for(
    embedded: bool,
    vars: &HashMap<String, String>,
    path: Option<&Path>,
    fallback: impl FnOnce() -> Result<Option<String>, String>,
) -> Result<Credentials, String> {
    if embedded {
        resolve(&HashMap::new(), None, fallback)
    } else {
        resolve(vars, path, fallback)
    }
}
pub fn bundle_env(executable: &Path) -> Option<PathBuf> {
    let path = crate::bundle::app_bundle(executable)?
        .parent()?
        .join(".env");
    path.is_file().then_some(path)
}
pub fn load() -> Result<Credentials, String> {
    let vars: HashMap<String, String> = std::env::vars().collect();
    let path = vars
        .get("FOTW_ENV_FILE")
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| bundle_env(&exe))
        })
        .or_else(|| {
            let local = PathBuf::from(".env");
            local.exists().then_some(local)
        });
    resolve_for(crate::embedded(), &vars, path.as_deref(), || {
        let store = OsKeyStore::new().map_err(|_| "Cannot access macOS Keychain".to_string())?;
        match store.get(SecretKey::ApiKey(Provider::Deepgram)) {
            Ok(secret) => Ok(Some(secret.expose().to_owned())),
            Err(SecretsError::NotFound { .. }) => Ok(None),
            Err(_) => Err("Keychain read failed. Unlock it and allow this app if prompted.".into()),
        }
    })
}

/// Resolve an explicitly configured cleanup variable, without any Keychain fallback.
pub fn resolve_named(
    vars: &HashMap<String, String>,
    path: Option<&Path>,
    name: &str,
) -> Result<SecretString, String> {
    if let Some(value) = vars.get(name).filter(|v| !v.trim().is_empty()) {
        return Ok(SecretString::new(value.clone()));
    }
    if let Some(path) = path {
        if std::fs::metadata(path)
            .map_err(|_| "Cleanup credential file unavailable")?
            .len()
            > 256 * 1024
        {
            return Err("Cleanup credential file unavailable".into());
        }
        for entry in
            dotenvy::from_path_iter(path).map_err(|_| "Cleanup credential file unavailable")?
        {
            let (key, value) = entry.map_err(|_| "Cleanup credential file unavailable")?;
            if key == name && !value.trim().is_empty() {
                return Ok(SecretString::new(value));
            }
        }
    }
    Err("Cleanup credential unavailable; raw transcript retained".into())
}
/// Called only after explicit cleanup/privacy/snippet admission.
pub fn load_named(name: &str) -> Result<SecretString, String> {
    let mut vars = HashMap::new();
    if let Ok(value) = std::env::var(name) {
        vars.insert(name.into(), value);
    }
    let file = std::env::var_os("FOTW_ENV_FILE")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| bundle_env(&exe))
        })
        .or_else(|| {
            PathBuf::from(".env")
                .is_file()
                .then(|| PathBuf::from(".env"))
        });
    resolve_named(&vars, file.as_deref(), name)
}
