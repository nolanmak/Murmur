//! Spoken replies (nolanmak/murmur-deprecated#112): Deepgram Aura through Murmur's existing Deepgram
//! credential, or the offline macOS voice. Text is never logged.
use fotw_secrets::SecretString;
use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

/// Deepgram Aura rejects longer request text.
pub const DEEPGRAM_CHUNK: usize = 1900;
/// About four minutes of `say` at normal speed: each process stays well
/// under the playback deadline and a stop takes effect between chunks.
pub const SYSTEM_CHUNK: usize = 4000;
pub const SPEEDS: [f32; 6] = [0.75, 1.0, 1.25, 1.5, 1.75, 2.0];
pub const DEEPGRAM: &str = "https://api.deepgram.com";
const MAX_AUDIO: usize = 24 * 1024 * 1024;
/// `say`'s default rate in words per minute.
const SAY_RATE: f32 = 175.0;

/// Plays a prepared file with a fixed system program. Tests use a fake.
pub trait Player: Send + Sync {
    fn play(&self, program: &Path, args: &[String], file: &Path) -> Result<(), String>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Voice {
    #[default]
    Deepgram,
    System,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub version: u32,
    pub voice: Voice,
    pub model: String,
    pub speed: f32,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            version: 1,
            voice: Voice::Deepgram,
            model: "aura-2-helena-en".into(),
            speed: 1.0,
        }
    }
}
impl Settings {
    pub fn path() -> Result<PathBuf, String> {
        Ok(crate::config::settings_dir()?.join("agent-voice.json"))
    }
    pub fn load(path: &Path) -> Result<Self, String> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(_) => return Err("Cannot read agent voice settings".into()),
        };
        if bytes.len() > 16384 {
            return Err("Agent voice settings too large".into());
        }
        let settings: Self =
            serde_json::from_slice(&bytes).map_err(|_| "Invalid agent voice settings")?;
        settings.validate()?;
        Ok(settings)
    }
    pub fn save(&self, path: &Path) -> Result<(), String> {
        self.validate()?;
        let dir = path.parent().ok_or("Invalid settings directory")?;
        std::fs::create_dir_all(dir).map_err(|_| "Cannot create settings directory")?;
        let mut temp =
            tempfile::NamedTempFile::new_in(dir).map_err(|_| "Cannot create settings file")?;
        serde_json::to_writer_pretty(&mut temp, self).map_err(|_| "Cannot write settings")?;
        temp.as_file()
            .sync_all()
            .map_err(|_| "Cannot sync settings")?;
        temp.persist(path).map_err(|_| "Cannot save settings")?;
        Ok(())
    }
    fn validate(&self) -> Result<(), String> {
        speed(self.speed as f64)?;
        valid_model(&self.model)
    }
}

pub(crate) fn valid_model(model: &str) -> Result<(), String> {
    if model.is_empty()
        || model.len() > 64
        || !model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err("Use a Deepgram Aura model name such as aura-2-helena-en".into());
    }
    Ok(())
}

pub enum Engine {
    Deepgram {
        base: String,
        key: SecretString,
        model: String,
    },
    System,
}
impl Engine {
    pub fn label(&self) -> &'static str {
        match self {
            Engine::Deepgram { .. } => "Deepgram",
            Engine::System => "macOS voice",
        }
    }
}

pub fn validate_text(text: &str) -> Result<&str, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("Speech text must not be empty".into());
    }
    Ok(text)
}

pub fn speed(value: f64) -> Result<f32, String> {
    SPEEDS
        .iter()
        .copied()
        .find(|s| (*s as f64 - value).abs() < 1e-6)
        .ok_or_else(|| "Use a speed of 0.75, 1, 1.25, 1.5, 1.75 or 2".into())
}

/// Splits at sentence ends (then whitespace, then inside overlong words) so
/// no part exceeds `max` chars, packing short pieces together. One pass,
/// linear in the text, since text length is uncapped (nolanmak/murmur-deprecated#123).
pub fn chunks(text: &str, max: usize) -> Vec<String> {
    let mut packer = Packer {
        out: Vec::new(),
        last: 0,
        max,
    };
    let mut sentence = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        sentence.push(c);
        let end =
            matches!(c, '.' | '!' | '?' | '\n') && chars.peek().is_none_or(|n| n.is_whitespace());
        if end || chars.peek().is_none() {
            packer.sentence(std::mem::take(&mut sentence).trim());
        }
    }
    packer.out
}

struct Packer {
    out: Vec<String>,
    /// Characters in the last part.
    last: usize,
    max: usize,
}
impl Packer {
    fn sentence(&mut self, sentence: &str) {
        let len = sentence.chars().count();
        if len <= self.max {
            return self.push(sentence, len);
        }
        // A run-on sentence: split on whitespace, hard-split overlong words.
        for word in sentence.split_whitespace() {
            let chars: Vec<char> = word.chars().collect();
            for piece in chars.chunks(self.max) {
                self.push(&piece.iter().collect::<String>(), piece.len());
            }
        }
    }
    fn push(&mut self, piece: &str, len: usize) {
        if piece.is_empty() {
            return;
        }
        match self.out.last_mut() {
            Some(last) if self.last + 1 + len <= self.max => {
                last.push(' ');
                last.push_str(piece);
                self.last += 1 + len;
            }
            _ => {
                self.out.push(piece.to_string());
                self.last = len;
            }
        }
    }
}

/// Picks the voice. Offline-all and the system choice never resolve a key;
/// a missing key falls back to the offline voice.
pub fn engine(
    settings: &Settings,
    offline_all: bool,
    key: impl FnOnce() -> Result<SecretString, String>,
) -> Engine {
    if offline_all || settings.voice == Voice::System {
        return Engine::System;
    }
    match key() {
        Ok(key) => Engine::Deepgram {
            base: DEEPGRAM.into(),
            key,
            model: settings.model.clone(),
        },
        Err(_) => Engine::System,
    }
}

/// Saved voice settings and whether Offline-all is on.
pub fn saved() -> Result<(Settings, bool), String> {
    let settings = Settings::load(&Settings::path()?)?;
    let offline =
        crate::cleanup_config::NetworkPolicy::load(&crate::cleanup_config::NetworkPolicy::path()?)?
            .offline_all;
    Ok((settings, offline))
}

pub type SettingsLoader = Box<dyn Fn() -> Result<(Settings, bool), String> + Send + Sync>;
pub type KeyLoader = Box<dyn Fn() -> Result<SecretString, String> + Send + Sync>;

/// A long-lived voice (MCP server, menu bar). Settings and Offline-all are
/// re-read for every request; only the Deepgram key is cached, because a
/// Keychain read takes seconds. One reply plays at a time.
pub struct Voicebox {
    settings: SettingsLoader,
    key: KeyLoader,
    cache: std::sync::Mutex<Option<SecretString>>,
    base: String,
    player: Box<dyn Player>,
    speaking: std::sync::Mutex<()>,
}

impl Voicebox {
    pub fn new(
        settings: SettingsLoader,
        key: KeyLoader,
        base: String,
        player: Box<dyn Player>,
    ) -> Self {
        Self {
            settings,
            key,
            cache: std::sync::Mutex::new(None),
            base,
            player,
            speaking: std::sync::Mutex::new(()),
        }
    }

    /// Murmur's saved settings, Offline-all and Deepgram credential.
    pub fn system() -> Self {
        Self::new(
            Box::new(saved),
            Box::new(|| crate::config::load().map(|credentials| credentials.key)),
            DEEPGRAM.into(),
            Box::new(Playback::default()),
        )
    }

    /// Speaks with the default player; returns the voice used.
    pub fn speak(&self, text: &str, speed: Option<f32>) -> Result<&'static str, String> {
        self.speak_with(text, speed, self.player.as_ref())
    }

    /// Speaks with `player` (a per-reply [`Playback`] that can be stopped).
    pub fn speak_with(
        &self,
        text: &str,
        speed: Option<f32>,
        player: &dyn Player,
    ) -> Result<&'static str, String> {
        validate_text(text)?;
        let _turn = self.speaking.lock().unwrap_or_else(|e| e.into_inner());
        let (settings, offline) = (self.settings)()?;
        let engine = engine(&settings, offline, || {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(key) = cache.as_ref() {
                return Ok(SecretString::new(key.expose()));
            }
            let key = (self.key)()?;
            *cache = Some(SecretString::new(key.expose()));
            Ok(key)
        });
        let engine = match engine {
            Engine::Deepgram { key, model, .. } => Engine::Deepgram {
                base: self.base.clone(),
                key,
                model,
            },
            Engine::System => Engine::System,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| "Cannot start speech runtime")?;
        runtime.block_on(speak(
            &engine,
            player,
            text,
            speed.unwrap_or(settings.speed),
        ))?;
        Ok(engine.label())
    }
}

pub async fn speak(
    engine: &Engine,
    player: &dyn Player,
    text: &str,
    speed: f32,
) -> Result<(), String> {
    let text = validate_text(text)?;
    let speed = self::speed(speed as f64)?;
    match engine {
        Engine::System => {
            let rate = ((SAY_RATE * speed).round() as u32).to_string();
            for part in chunks(text, SYSTEM_CHUNK) {
                let file = private_file(part.as_bytes(), "txt")?;
                player.play(
                    Path::new("/usr/bin/say"),
                    &[
                        "-r".into(),
                        rate.clone(),
                        "-f".into(),
                        path_arg(file.path()),
                    ],
                    file.path(),
                )?;
            }
            Ok(())
        }
        Engine::Deepgram { base, key, model } => {
            valid_model(model)?;
            let client = client()?;
            for part in chunks(text, DEEPGRAM_CHUNK) {
                let audio = deepgram(&client, base, key, model, "encoding=mp3", &part).await?;
                let file = private_file(&audio, "mp3")?;
                player.play(
                    Path::new("/usr/bin/afplay"),
                    &[
                        "--rate".into(),
                        format!("{speed}"),
                        "--rQuality".into(),
                        "1".into(),
                        path_arg(file.path()),
                    ],
                    file.path(),
                )?;
            }
            Ok(())
        }
    }
}

/// No redirects (the token must not follow one) and a per-request deadline.
pub(crate) fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|_| "Cannot start speech client".into())
}

/// One Aura request; `format` is the query after the model, such as
/// `encoding=mp3`.
pub(crate) async fn deepgram(
    client: &reqwest::Client,
    base: &str,
    key: &SecretString,
    model: &str,
    format: &str,
    text: &str,
) -> Result<Vec<u8>, String> {
    let url = format!(
        "{}/v1/speak?model={model}&{format}",
        base.trim_end_matches('/')
    );
    let mut response = client
        .post(url)
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Token {}", key.expose()),
        )
        .json(&serde_json::json!({ "text": text }))
        .send()
        .await
        .map_err(|_| "Deepgram speech is unreachable")?;
    let status = response.status();
    if !status.is_success() {
        return Err(match status.as_u16() {
            401 | 403 => "Deepgram rejected the speech key".into(),
            429 => "Deepgram speech is rate limited".into(),
            code => format!("Deepgram speech failed (HTTP {code})"),
        });
    }
    let mime = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !mime.starts_with("audio/") && !mime.starts_with("application/octet-stream") {
        return Err("Deepgram did not return audio".into());
    }
    let mut audio = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "Deepgram speech was interrupted")?
    {
        audio.extend_from_slice(&chunk);
        if audio.len() > MAX_AUDIO {
            return Err("Speech output exceeded 24 MB".into());
        }
    }
    if audio.is_empty() {
        return Err("Deepgram returned empty audio".into());
    }
    Ok(audio)
}

/// A 0600 temp file, removed when dropped (after playback or on failure).
pub(crate) fn private_file(
    bytes: &[u8],
    extension: &str,
) -> Result<tempfile::NamedTempFile, String> {
    let mut file = tempfile::Builder::new()
        .prefix("murmur-speech-")
        .suffix(&format!(".{extension}"))
        .tempfile()
        .map_err(|_| "Cannot prepare speech audio")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o600))
            .map_err(|_| "Cannot prepare speech audio")?;
    }
    file.write_all(bytes)
        .and_then(|_| file.flush())
        .map_err(|_| "Cannot prepare speech audio")?;
    Ok(file)
}

pub(crate) fn path_arg(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Runs the player as a child process. `stop` ends current playback; used
/// when a new dictation starts while a reply is still being spoken (nolanmak/murmur-deprecated#114).
#[derive(Clone, Default)]
pub struct Playback {
    child: std::sync::Arc<std::sync::Mutex<Option<std::process::Child>>>,
    stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
}
impl Playback {
    pub fn stop(&self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(child) = self
            .child
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            let _ = child.kill();
            // Silent before this returns: hands-free listening starts next.
            let _ = child.wait();
        }
    }
    pub fn stopped(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::SeqCst)
    }
}
impl Player for Playback {
    fn play(&self, program: &Path, args: &[String], _file: &Path) -> Result<(), String> {
        if self.stopped() {
            return Err("Speech stopped".into());
        }
        let _speaking = super::speaking::path()
            .ok()
            .and_then(|path| super::speaking::mark(&path));
        let child = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|_| "Cannot start audio playback")?;
        {
            // stop() sets the flag before taking this lock: either we see
            // the flag here, or stop() sees and kills the registered child.
            let mut slot = self.child.lock().unwrap_or_else(|e| e.into_inner());
            let mut child = child;
            if self.stopped() {
                let _ = child.kill();
                let _ = child.wait();
                return Err("Speech stopped".into());
            }
            *slot = Some(child);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(600);
        loop {
            let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
            let Some(child) = guard.as_mut() else {
                return Err("Speech stopped".into());
            };
            match child.try_wait() {
                Ok(Some(status)) => {
                    *guard = None;
                    drop(guard);
                    if self.stopped() {
                        return Err("Speech stopped".into());
                    }
                    return if status.success() {
                        Ok(())
                    } else {
                        Err("Audio playback failed".into())
                    };
                }
                Ok(None) if std::time::Instant::now() > deadline => {
                    let _ = child.kill();
                    *guard = None;
                    return Err("Audio playback timed out".into());
                }
                Ok(None) => {}
                Err(_) => return Err("Audio playback failed".into()),
            }
            drop(guard);
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// `murmur agent voice …`
pub fn command(args: &[String], path: &Path) -> Result<String, String> {
    let mut settings = Settings::load(path)?;
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["status"] | [] => {}
        ["system"] => settings.voice = Voice::System,
        ["deepgram"] => settings.voice = Voice::Deepgram,
        ["deepgram", model] => {
            valid_model(model)?;
            settings.voice = Voice::Deepgram;
            settings.model = model.into();
        }
        ["speed", value] => {
            settings.speed = speed(value.parse::<f64>().map_err(|_| "Speed must be a number")?)?
        }
        _ => return Err(VOICE_USAGE.into()),
    }
    if !matches!(args.first().map(String::as_str), None | Some("status")) {
        settings.save(path)?;
    }
    Ok(format!(
        "Agent voice: {}{}; speed {}. Offline-all and a missing Deepgram key use the macOS voice.",
        match settings.voice {
            Voice::Deepgram => "deepgram",
            Voice::System => "system (offline)",
        },
        if settings.voice == Voice::Deepgram {
            format!(" ({})", settings.model)
        } else {
            String::new()
        },
        settings.speed
    ))
}
pub const VOICE_USAGE: &str = "Usage: murmur agent voice status | system | deepgram [AURA_MODEL] | speed 0.75|1|1.25|1.5|1.75|2";
