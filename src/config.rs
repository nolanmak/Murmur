//! Read-only credential resolution. Dotenv is parsed, never sourced by a shell.
use fotw_secrets::{KeyStore, OsKeyStore, Provider, SecretKey, SecretString};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};
const DEEPGRAM_KEY: &str = "DEEPGRAM_API_KEY";
const KEYCHAIN_READ_ERROR: &str = "Keychain read failed. Unlock it and allow this app if prompted.";

#[derive(Debug)]
pub struct Credentials {
    pub key: SecretString,
    pub source: &'static str,
}
/// Validate a supplied dotenv path before applying credential precedence.
pub fn resolve(
    vars: &HashMap<String, String>,
    path: Option<&Path>,
    fallback: impl FnOnce() -> Result<Option<String>, String>,
) -> Result<Credentials, String> {
    let mut file_key = None;
    if let Some(path) = path {
        const FILE_READ_ERROR: &str = "Cannot read the configured .env file";
        for entry in dotenvy::from_path_iter(path).map_err(|_| FILE_READ_ERROR)? {
            let (name, value) = entry.map_err(|err| match err {
                dotenvy::Error::Io(_) => FILE_READ_ERROR,
                _ => "Invalid .env syntax; values withheld",
            })?;
            if name == DEEPGRAM_KEY {
                file_key = Some(value);
            }
        }
    }
    if let Some(key) = vars.get(DEEPGRAM_KEY).filter(|s| !s.trim().is_empty()) {
        return Ok(Credentials {
            key: SecretString::new(key.clone()),
            source: "environment",
        });
    }
    if let Some(key) = file_key.filter(|s| !s.trim().is_empty()) {
        return Ok(Credentials {
            key: SecretString::new(key),
            source: "dotenv",
        });
    }
    match fallback().map_err(|_| KEYCHAIN_READ_ERROR)? {
        Some(key) if !key.trim().is_empty() => Ok(Credentials {
            key: SecretString::new(key),
            source: "FlyOnTheWall Keychain",
        }),
        _ => Err(
            "No Deepgram key. Configure DEEPGRAM_API_KEY or FlyOnTheWall's Keychain key.".into(),
        ),
    }
}
pub fn bundle_env(executable: &Path) -> Option<PathBuf> {
    let path = crate::login_item::app_bundle(executable)?
        .parent()?
        .join(".env");
    path.is_file().then_some(path)
}
pub fn load() -> Result<Credentials, String> {
    let process_key = std::env::var(DEEPGRAM_KEY)
        .ok()
        .filter(|s| !s.trim().is_empty());
    let path = std::env::var_os("FOTW_ENV_FILE")
        .filter(|s| !s.to_string_lossy().trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            // Only discover implicit files when the process has no key.
            if process_key.is_some() {
                return None;
            }
            std::env::current_exe()
                .ok()
                .and_then(|exe| bundle_env(&exe))
                .or_else(|| {
                    let local = PathBuf::from(".env");
                    local.exists().then_some(local)
                })
        });
    let vars = process_key
        .into_iter()
        .map(|key| (DEEPGRAM_KEY.to_owned(), key))
        .collect();
    resolve(&vars, path.as_deref(), || {
        let store = OsKeyStore::new().map_err(|_| KEYCHAIN_READ_ERROR.to_owned())?;
        match store.get(SecretKey::ApiKey(Provider::Deepgram)) {
            Ok(key) => Ok(Some(key.expose().to_owned())),
            Err(err) if err.is_not_found() => Ok(None),
            Err(_) => Err(KEYCHAIN_READ_ERROR.into()),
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
