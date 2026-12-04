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
    resolve(&vars, path.as_deref(), || {
        let store = OsKeyStore::new().map_err(|_| "Cannot access macOS Keychain".to_string())?;
        deepgram_key_result(store.get(SecretKey::ApiKey(Provider::Deepgram)))
    })
}

fn deepgram_key_result(
    result: Result<SecretString, SecretsError>,
) -> Result<Option<String>, String> {
    match result {
        Ok(secret) => Ok(Some(secret.expose().to_owned())),
        Err(SecretsError::NotFound { .. }) => Ok(None),
        Err(_) => Err("Keychain read failed. Unlock it and allow this app if prompted.".into()),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_deepgram_key_and_denied_store_have_distinct_messages() {
        let key = "apikey:deepgram".to_string();
        let missing = resolve(&HashMap::new(), None, || {
            deepgram_key_result(Err(SecretsError::NotFound { key: key.clone() }))
        })
        .unwrap_err();
        let denied = resolve(&HashMap::new(), None, || {
            deepgram_key_result(Err(SecretsError::AccessDenied {
                operation: "reading",
                key,
                detail: "private store detail".into(),
            }))
        })
        .unwrap_err();
        assert!(missing.contains("No Deepgram key"));
        assert!(denied.contains("Unlock"));
        assert!(!denied.contains("private store detail"));
    }
}
