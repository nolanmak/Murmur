//! Read-only credential resolution. Dotenv is parsed, never sourced by a shell.
use fotw_secrets::SecretString;
#[cfg(not(target_os = "linux"))]
use fotw_secrets::{KeyStore, OsKeyStore, Provider, SecretKey};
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
#[cfg(target_os = "linux")]
pub fn load() -> Result<Credentials, String> {
    let (key, source) = linux_credential("DEEPGRAM_API_KEY")?
        .ok_or("No Deepgram key. Configure DEEPGRAM_API_KEY or the Murmur .env file.")?;
    if !key.expose().bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err("Invalid Deepgram key; value withheld".into());
    }
    Ok(Credentials { key, source })
}

#[cfg(target_os = "linux")]
fn linux_credential(name: &str) -> Result<Option<(SecretString, &'static str)>, String> {
    use rustix::fs::{Mode, OFlags, open};
    use std::{fs::File, io::Read, os::unix::fs::MetadataExt};

    if let Some(value) = std::env::var_os(name).filter(|value| !value.is_empty()) {
        let value = value
            .into_string()
            .map_err(|_| "Invalid credential encoding")?;
        if !value.trim().is_empty() {
            return Ok(Some((SecretString::new(value), "environment")));
        }
    }

    let explicit = std::env::var_os("FOTW_ENV_FILE").filter(|path| !path.is_empty());
    let path = match &explicit {
        Some(path) => PathBuf::from(path),
        None => settings_dir()?.join(".env"),
    };
    // Open once and check the actual descriptor before parsing. A FIFO must
    // never block startup and a symlink must never redirect credential reads.
    let fd = match open(
        &path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) if explicit.is_none() => return Ok(None),
        Err(_) => return Err("Cannot read the configured .env file".into()),
    };
    let file = File::from(fd);
    let metadata = file
        .metadata()
        .map_err(|_| "Cannot inspect the configured .env file")?;
    if !metadata.is_file()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || !matches!(metadata.mode() & 0o7777, 0o400 | 0o600)
    {
        return Err(
            "The .env file must be a regular file owned by you with mode 0600 or 0400".into(),
        );
    }
    const MAX_ENV_BYTES: u64 = 256 * 1024;
    let mut contents = Vec::new();
    file.take(MAX_ENV_BYTES + 1)
        .read_to_end(&mut contents)
        .map_err(|_| "Cannot read the configured .env file")?;
    if contents.len() as u64 > MAX_ENV_BYTES {
        return Err("The .env file exceeds 256 KiB".into());
    }
    let mut value = None;
    for entry in dotenvy::from_read_iter(contents.as_slice()) {
        let (key, entry_value) = entry.map_err(|_| "Invalid .env syntax; values withheld")?;
        if key == name {
            value = Some(entry_value);
        }
    }
    Ok(value
        .filter(|value| !value.trim().is_empty())
        .map(|value| (SecretString::new(value), "dotenv")))
}

pub(crate) fn settings_dir() -> Result<PathBuf, String> {
    #[cfg(target_os = "linux")]
    if let Some(path) = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return Ok(path.join("murmur"));
    }
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .ok_or("Cannot locate home directory")?;
    #[cfg(target_os = "linux")]
    {
        Ok(PathBuf::from(home).join(".config/murmur"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(PathBuf::from(home).join("Library/Application Support/Murmur"))
    }
}

#[cfg(not(target_os = "linux"))]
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
        store
            .get(SecretKey::ApiKey(Provider::Deepgram))
            .map(|s| Some(s.expose().to_owned()))
            .map_err(|_| {
                "Keychain read failed. Unlock it and allow this app if prompted.".to_string()
            })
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
#[cfg(target_os = "linux")]
pub fn load_named(name: &str) -> Result<SecretString, String> {
    linux_credential(name)?
        .map(|(key, _)| key)
        .ok_or_else(|| "Cleanup credential unavailable; raw transcript retained".into())
}

#[cfg(not(target_os = "linux"))]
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
