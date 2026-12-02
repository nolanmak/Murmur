//! Shared Codex app-server session discovery and live notifications.
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::net::UnixStream;
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) fn socket_path(explicit: Option<&str>) -> Result<PathBuf, String> {
    let path = match explicit {
        Some(path) => PathBuf::from(path),
        None => {
            let root = std::env::var_os("CODEX_HOME")
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")))
                .ok_or("Cannot locate Codex home; pass --socket PATH")?;
            root.join("app-server-control/app-server-control.sock")
        }
    };
    if !path.is_absolute() {
        return Err("Use an absolute Codex socket path".into());
    }
    Ok(path)
}

pub(super) struct Codex {
    socket: WebSocketStream<UnixStream>,
    next_id: u64,
}

impl Codex {
    pub(super) async fn connect(path: &Path) -> Result<Self, String> {
        let socket = tokio::time::timeout(REQUEST_TIMEOUT, async {
            let stream = UnixStream::connect(path).await.map_err(|_| {
                "Cannot connect to the Codex app server; start the shared daemon or pass --socket PATH"
            })?;
            let (socket, _) = tokio_tungstenite::client_async("ws://localhost/", stream)
                .await.map_err(|_| "Cannot open the Codex app-server WebSocket")?;
            Ok::<_, &str>(socket)
        }).await.map_err(|_| "Codex connection timed out")??;
        let mut client = Self { socket, next_id: 0 };
        client
            .request(
                "initialize",
                json!({
                    "clientInfo": {"name": "murmur", "version": env!("CARGO_PKG_VERSION")},
                    "capabilities": {"experimentalApi": true}
                }),
            )
            .await?;
        client.send(json!({"method": "initialized"})).await?;
        Ok(client)
    }

    pub(super) async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        tokio::time::timeout(REQUEST_TIMEOUT, async {
            self.send(json!({"id": id, "method": method, "params": params}))
                .await?;
            loop {
                let reply = self.receive().await?;
                if reply["id"].as_u64() == Some(id) {
                    return reply
                        .get("result")
                        .cloned()
                        .ok_or_else(|| format!("Codex rejected {method}"));
                }
            }
        })
        .await
        .map_err(|_| format!("Codex timed out on {method}"))?
    }

    async fn send(&mut self, value: Value) -> Result<(), String> {
        self.socket
            .send(Message::Text(value.to_string().into()))
            .await
            .map_err(|_| "Cannot write to the Codex app server".into())
    }

    pub(super) async fn receive(&mut self) -> Result<Value, String> {
        while let Some(frame) = self.socket.next().await {
            match frame.map_err(|_| "Lost the Codex app-server connection")? {
                Message::Text(text) => {
                    return serde_json::from_str(text.as_str())
                        .map_err(|_| "Codex sent an invalid message".into());
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        Err("Lost the Codex app-server connection".into())
    }
}

pub(super) async fn list(path: &Path) -> Result<(), String> {
    let mut client = Codex::connect(path).await?;
    let mut cursor = Value::Null;
    let mut found = false;
    loop {
        let result = client
            .request(
                "thread/list",
                json!({
                    "limit": 50, "sortKey": "updated_at", "cursor": cursor, "useStateDbOnly": true
                }),
            )
            .await?;
        let threads = result["data"]
            .as_array()
            .ok_or("Codex returned an invalid session list")?;
        for thread in threads {
            let Some(id) = thread["id"]
                .as_str()
                .filter(|id| super::history::is_uuid(id))
            else {
                continue;
            };
            if !found {
                println!("SESSION UUID                          STATUS       NAME / DIRECTORY");
                found = true;
            }
            let status = cell(&thread["status"]["type"], 12);
            let name = cell(&thread["name"], 72);
            let cwd = cell(&thread["cwd"], 100);
            println!("{id}  {status:<12} {name}  {cwd}");
        }
        let next = &result["nextCursor"];
        if !next.is_string() || *next == cursor {
            break;
        }
        cursor = next.clone();
    }
    if !found {
        println!("No Codex sessions found.");
    }
    Ok(())
}

fn cell(value: &Value, max: usize) -> String {
    value
        .as_str()
        .unwrap_or("-")
        .chars()
        .filter(|ch| !ch.is_control())
        .take(max)
        .collect()
}

#[cfg(target_os = "macos")]
pub(super) async fn queue(path: &Path, thread: &str, text: &str) -> Result<(), String> {
    use std::process::Stdio;

    let remote = format!(
        "unix://{}",
        path.to_str().ok_or("Codex socket path must be UTF-8")?
    );
    let mut command = tokio::process::Command::new("codex");
    command
        .args(["queue", "--remote", &remote, "--thread", thread])
        .arg(format!("--message={text}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let status = tokio::time::timeout(REQUEST_TIMEOUT, command.status())
        .await
        .map_err(|_| "Codex queue timed out; check the session before resending")?
        .map_err(|_| "Cannot run codex queue; check that Codex is on PATH")?;
    if !status.success() {
        return Err("Codex queue failed; check the session and installed Codex version".into());
    }
    Ok(())
}
