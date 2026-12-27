//! Read-only previews of native Codex/Claude histories (nolanmak/murmur-deprecated#112). Bounded to
//! the last 1 MB and 40 messages; never writes or follows symlinks.
use super::Agent;
use serde::Serialize;
use serde_json::Value;
use std::{
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

pub const TAIL_BYTES: u64 = 1024 * 1024;
pub const MAX_MESSAGES: usize = 40;

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Message {
    pub role: String,
    pub text: String,
    pub timestamp: Option<String>,
    pub id: Option<String>,
}

pub fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.chars().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == '-'
            } else {
                c.is_ascii_hexdigit() && !c.is_ascii_uppercase()
            }
        })
}

fn text_blocks(content: &Value, kinds: &[&str]) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter(|x| {
                x.get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| kinds.contains(&t))
            })
            .filter_map(|x| x.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// One native JSONL record as a user/assistant message, if it is one.
pub fn message(record: &Value, agent: Agent) -> Option<Message> {
    match agent {
        Agent::Codex => {
            let payload = record.get("payload")?;
            if record.get("type")? != "response_item" || payload.get("type")? != "message" {
                return None;
            }
            let role = payload.get("role")?.as_str()?;
            if role != "user" && role != "assistant" {
                return None;
            }
            let text = text_blocks(
                payload.get("content")?,
                &["input_text", "output_text", "text"],
            );
            (!text.is_empty()).then(|| Message {
                role: role.into(),
                text,
                timestamp: string(record.get("timestamp")),
                id: string(record.get("ordinal")).or_else(|| string(record.get("timestamp"))),
            })
        }
        Agent::Claude => {
            let role = record.get("type")?.as_str()?;
            if role != "user" && role != "assistant" {
                return None;
            }
            let text = text_blocks(record.get("message")?.get("content")?, &["text"]);
            (!text.is_empty()).then(|| Message {
                role: role.into(),
                text,
                timestamp: string(record.get("timestamp")),
                id: string(record.get("uuid")),
            })
        }
    }
}

/// `truncated`: the bytes start mid-file, so the first line may be cut.
pub fn parse(bytes: &[u8], agent: Agent, truncated: bool) -> Vec<Message> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = text.split('\n');
    if truncated {
        lines.next();
    }
    let mut messages: Vec<Message> = lines
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|record| message(&record, agent))
        .collect();
    let excess = messages.len().saturating_sub(MAX_MESSAGES);
    messages.drain(..excess);
    messages
}

pub fn read(path: &Path, agent: Agent) -> Result<Vec<Message>, String> {
    let Some(mut file) = open_owned(path)? else {
        return Ok(Vec::new());
    };
    let size = file
        .metadata()
        .map_err(|_| "Cannot stat native session history")?
        .len();

    let start = size.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start))
        .map_err(|_| "Cannot read native session history")?;
    let mut bytes = Vec::new();
    file.take(TAIL_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|_| "Cannot read native session history")?;
    Ok(parse(&bytes, agent, start > 0))
}

fn owned(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.uid() == rustix::process::getuid().as_raw()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

pub(super) fn open_owned(path: &Path) -> Result<Option<std::fs::File>, String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Never follow a symlink swapped in after lookup.
        options.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Cannot read native session history".into()),
    };
    let meta = file
        .metadata()
        .map_err(|_| "Cannot read native session history")?;
    if !meta.is_file() || !owned(&meta) {
        return Err("Native session history is not a regular file you own".into());
    }
    Ok(Some(file))
}

fn dirs(path: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(path) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    // Newest Codex date folders first.
    dirs.sort_unstable_by(|a, b| b.cmp(a));
    dirs
}

fn files(
    home: &Path,
    agent: Agent,
) -> impl Iterator<Item = (String, PathBuf, std::time::SystemTime)> {
    let (base, sub, depth) = match agent {
        Agent::Codex => (".codex", "sessions", 3),
        Agent::Claude => (".claude", "projects", 1),
    };
    let mut root = home.to_path_buf();
    let valid = [base, sub].into_iter().all(|part| {
        root.push(part);
        root.symlink_metadata().is_ok_and(|m| m.is_dir())
    });
    let mut folders = if valid { vec![root] } else { vec![] };
    for _ in 0..depth {
        folders = folders.into_iter().flat_map(|d| dirs(&d)).collect();
    }
    folders
        .into_iter()
        .flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten())
        .filter_map(move |entry| {
            let name = entry.file_name();
            let stem = name.to_str()?.strip_suffix(".jsonl")?;
            let id = match agent {
                Agent::Codex => {
                    let stem = stem.strip_prefix("rollout-")?;
                    stem.get(..stem.len().checked_sub(36)?)?.strip_suffix('-')?;
                    &stem[stem.len() - 36..]
                }
                Agent::Claude => stem,
            };
            if !is_uuid(id) {
                return None;
            }
            let meta = entry.metadata().ok()?;
            (meta.is_file() && owned(&meta)).then(|| {
                (
                    id.to_owned(),
                    entry.path(),
                    meta.modified().unwrap_or(std::time::UNIX_EPOCH),
                )
            })
        })
}

/// Finds a native session file by UUID under `home`.
pub fn locate(home: &Path, agent: Agent, id: &str) -> Result<Option<PathBuf>, String> {
    if !is_uuid(id) {
        return Err("Provide the native agent and session UUID".into());
    }
    Ok(files(home, agent)
        .find(|(key, _, _)| key == id)
        .map(|(_, path, _)| path))
}

/// Only filesystem metadata is exposed, never prompts or working directories.
pub fn dashboard(home: &Path) -> String {
    let mut rows = [Agent::Codex, Agent::Claude]
        .into_iter()
        .flat_map(|agent| files(home, agent).map(move |(id, _, time)| (time, agent.name(), id)))
        .collect::<Vec<_>>();
    rows.sort_unstable_by(|a, b| b.cmp(a));
    let mut out = String::from("AGENT   SESSION UUID                          LAST MODIFIED\n");
    for (time, name, id) in rows.into_iter().take(40) {
        let mins = time.elapsed().unwrap_or_default().as_secs() / 60;
        out.push_str(&format!("{name:7} {id}  {mins}m ago\n"));
    }
    out
}
