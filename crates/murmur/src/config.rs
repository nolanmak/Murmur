//! Read-only credential resolution. Dotenv is parsed, never sourced by a shell.
use fotw_secrets::{KeyStore, OsKeyStore, Provider, SecretKey, SecretString, SecretsError};
use std::{
    collections::HashMap,
    ffi::OsString,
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
/// Murmur's folder under the XDG configuration home. A relative or empty
/// `XDG_CONFIG_HOME` is ignored, as the specification asks.
fn xdg_dir(home: Option<&Path>, xdg: Option<&Path>) -> Result<PathBuf, String> {
    let base = match (xdg.filter(|path| path.is_absolute()), home) {
        (Some(xdg), _) => xdg.to_owned(),
        (None, Some(home)) => home.join(".config"),
        (None, None) => return Err("Cannot locate home directory".into()),
    };
    Ok(base.join("murmur"))
}

/// Where settings are kept. On Linux that is the XDG folder, except that
/// settings from builds that used the macOS location stay there until they are
/// moved: reading some files from each would lose choices silently.
pub fn settings_dir_for(
    linux: bool,
    home: Option<OsString>,
    xdg: Option<OsString>,
) -> Result<PathBuf, String> {
    let home = home.filter(|home| !home.is_empty()).map(PathBuf::from);
    let earlier = home
        .as_ref()
        .map(|home| home.join("Library/Application Support/Murmur"));
    if !linux {
        return earlier.ok_or_else(|| "Cannot locate home directory".into());
    }
    let dir = xdg_dir(home.as_deref(), xdg.as_ref().map(Path::new))?;
    let saved = |dir: &Path| {
        std::fs::read_dir(dir).is_ok_and(|entries| {
            entries
                .filter_map(Result::ok)
                .any(|entry| entry.path().extension().is_some_and(|e| e == "json"))
        })
    };
    Ok(match earlier {
        Some(earlier) if saved(&earlier) && !saved(&dir) => earlier,
        _ => dir,
    })
}

pub fn settings_dir() -> Result<PathBuf, String> {
    settings_dir_for(
        cfg!(target_os = "linux"),
        std::env::var_os("HOME"),
        std::env::var_os("XDG_CONFIG_HOME"),
    )
}

/// `murmur.env` in `dir`, if there is one. It holds keys, so one that other
/// users can read is an error rather than something to use or skip quietly.
pub fn private_env(dir: &Path) -> Result<Option<PathBuf>, String> {
    let path = dir.join("murmur.env");
    let metadata = match std::fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Cannot read murmur.env in Murmur's settings folder".into()),
    };
    if !metadata.is_file() {
        return Err("murmur.env in Murmur's settings folder is not a file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(
                "Other users can read the keys in murmur.env. Run chmod 600 on it, then retry."
                    .into(),
            );
        }
    }
    Ok(Some(path))
}

/// The key file for this process: the one `FOTW_ENV_FILE` names, the one beside
/// the app bundle, `murmur.env` in the settings folder on Linux, then `.env` in
/// the working directory.
fn env_file() -> Result<Option<PathBuf>, String> {
    if let Some(file) = std::env::var_os("FOTW_ENV_FILE")
        && !file.to_string_lossy().trim().is_empty()
    {
        return Ok(Some(file.into()));
    }
    if let Some(file) = std::env::current_exe()
        .ok()
        .and_then(|exe| bundle_env(&exe))
    {
        return Ok(Some(file));
    }
    if cfg!(target_os = "linux") {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
        if let Some(file) = private_env(&xdg_dir(home.as_deref(), xdg.as_deref())?)? {
            return Ok(Some(file));
        }
    }
    let local = PathBuf::from(".env");
    Ok(local.is_file().then_some(local))
}

pub fn load() -> Result<Credentials, String> {
    let vars: HashMap<String, String> = std::env::vars().collect();
    // A key in the process environment needs no file, and neither does a
    // process inside the recorder's app, which ignores them.
    let path = if crate::embedded()
        || vars
            .get("DEEPGRAM_API_KEY")
            .is_some_and(|key| !key.trim().is_empty())
    {
        None
    } else {
        env_file()?
    };
    resolve_for(crate::embedded(), &vars, path.as_deref(), || {
        let store = OsKeyStore::new().map_err(|_| {
            if cfg!(target_os = "linux") {
                "Cannot access the desktop keyring"
            } else {
                "Cannot access macOS Keychain"
            }
            .to_string()
        })?;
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
    let file = if vars.values().any(|value: &String| !value.trim().is_empty()) {
        None
    } else {
        env_file()?
    };
    resolve_named(&vars, file.as_deref(), name)
}
