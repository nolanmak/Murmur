//! Talk to this meeting (#372 D12, D13): the daemon side.
//!
//! A click writes two files into one fixed workspace directory and asks
//! Terminal to run one of them:
//!
//! - `murmur-meetings.mcp.json`, the MCP config Claude Code loads, naming this
//!   daemon's own binary and library;
//! - `talk.sh`, a constant launcher whose only variable parts are three
//!   single-quoted paths the daemon owns.
//!
//! # Why nothing is spliced
//!
//! The meeting id arrives at `talk.sh` as `$2` and is expanded once, inside
//! double quotes, never re-evaluated. `osascript` gets the script path, the
//! client and the id as **argv**, so no value is ever pasted into AppleScript
//! source. Paths containing `'`, `"`, `\` or a control character are refused
//! ([`TalkError::UnsupportedPath`]) rather than escaped, which is what lets a
//! plain single-quote be correct for the shell and for the TOML string inside
//! the codex `-c` argument at the same time.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use fotw_store::Db;
use fotw_web::talk::{TalkClient, TalkControl, TalkError};

/// The workspace directory under the data root.
pub const WORKSPACE_DIR: &str = "agent-workspace";
/// The MCP config file Claude Code loads.
pub const MCP_CONFIG: &str = "murmur-meetings.mcp.json";
/// The config file Talk wrote before the rename; removed when Talk next runs.
const OLD_MCP_CONFIG: &str = "flyonthewall.mcp.json";
/// The launcher Terminal runs.
pub const SCRIPT: &str = "talk.sh";
/// How long `osascript` may take before the launch counts as failed.
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(10);

/// The first message the agent sees. Constant: its only variable is `$2`,
/// the validated meeting id. No backticks, quotes, apostrophes or other `$`.
pub const PROMPT: &str = "You are helping me with Murmur meeting $2. First call the murmur-meetings \
get_meeting tool with that id, then wait for my instructions. When I ask you to change the summary, \
show me the new text and call save_summary only after I say yes.";

/// True when a path can be single-quoted for the shell and embedded in a
/// TOML basic string without escaping.
#[must_use]
pub fn path_is_safe(path: &Path) -> bool {
    path.to_str().is_some_and(|s| {
        !s.chars()
            .any(|c| matches!(c, '\'' | '"' | '\\') || c.is_control())
    })
}

/// The `talk.sh` text. Callers must have checked every path with
/// [`path_is_safe`].
#[must_use]
pub fn talk_script(fotwd: &Path, sessions: &Path, ws: &Path) -> String {
    let fotwd = fotwd.display();
    let sessions = sessions.display();
    let ws = ws.display();
    format!(
        "#!/bin/sh\n\
         # Written by Murmur for Talk (#372). Regenerated on every launch.\n\
         # $1 = client (claude|codex), $2 = meeting id (validated by the daemon)\n\
         cd '{ws}' || exit 1\n\
         P=\"{PROMPT}\"\n\
         case \"$1\" in\n\
         \x20 claude) exec claude \"$P\" --mcp-config '{ws}/{MCP_CONFIG}' ;;\n\
         \x20 codex)  exec codex -c 'mcp_servers.murmur-meetings.command=\"{fotwd}\"' \
         -c 'mcp_servers.murmur-meetings.args=[\"mcp\",\"{sessions}\",\"--client\",\"codex\"]' \"$P\" ;;\n\
         \x20 *) echo \"unknown client\" >&2; exit 2 ;;\n\
         esac\n"
    )
}

/// The `murmur-meetings.mcp.json` text, built with `serde_json`.
#[must_use]
pub fn mcp_config(fotwd: &Path, sessions: &Path) -> String {
    let doc = serde_json::json!({
        "mcpServers": {
            crate::mcp::SERVER_NAME: {
                "command": fotwd.to_string_lossy(),
                "args": ["mcp", sessions.to_string_lossy(), "--client", TalkClient::Claude.mcp_client()],
            }
        }
    });
    serde_json::to_string_pretty(&doc).unwrap_or_default()
}

/// Write both files atomically (temp file, then rename). `talk.sh` is 0700.
///
/// # Errors
///
/// Any filesystem failure.
#[cfg(unix)]
pub fn write_workspace(ws: &Path, fotwd: &Path, sessions: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(ws)?;
    // Not needed by anything now; a leftover would only confuse.
    let _ = std::fs::remove_file(ws.join(OLD_MCP_CONFIG));
    write_atomic(&ws.join(MCP_CONFIG), &mcp_config(fotwd, sessions), 0o600)?;
    write_atomic(&ws.join(SCRIPT), &talk_script(fotwd, sessions, ws), 0o700)
}

/// Refuse to create a Talk workspace on Windows.
///
/// # Errors
/// Always returns [`std::io::ErrorKind::Unsupported`].
#[cfg(windows)]
pub fn write_workspace(_: &Path, _: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Talk requires a macOS app bundle",
    ))
}

#[cfg(unix)]
fn write_atomic(path: &Path, text: &str, mode: u32) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
    std::fs::rename(&tmp, path)
}

/// True when `exe` sits in an app bundle's `Contents/MacOS/`.
#[must_use]
pub fn in_bundle(exe: &Path) -> bool {
    cfg!(unix) && exe.parent().is_some_and(|d| d.ends_with("Contents/MacOS"))
}

/// Asks the OS to run the launcher. A trait so tests never open Terminal.
pub trait Launcher: Send + Sync {
    /// Run `script client meeting_id` in a new Terminal window.
    ///
    /// # Errors
    ///
    /// [`TalkError::AutomationDenied`] or [`TalkError::LaunchFailed`].
    fn launch(&self, script: &Path, client: &str, meeting_id: &str) -> Result<(), TalkError>;
}

/// The AppleScript `osascript` runs. Constant: values arrive as argv.
pub const APPLESCRIPT: &str = r#"on run argv
  tell application "Terminal"
    activate
    do script (quoted form of (item 1 of argv)) & " " & (item 2 of argv) & " " & (item 3 of argv)
  end tell
end run"#;

/// Where Ghostty may be installed.
const GHOSTTY_PATHS: [&str; 1] = ["/Applications/Ghostty.app"];

/// The first installed preferred terminal, or `None` for Terminal.app.
#[must_use]
pub fn pick_terminal(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates.iter().find(|p| p.is_dir()).cloned()
}

/// `open` arguments that start a new Ghostty window running the launcher.
/// Values travel as argv; Ghostty's `-e` takes the rest as the command.
#[must_use]
pub fn ghostty_argv(
    app: &Path,
    script: &Path,
    client: &str,
    meeting_id: &str,
) -> Vec<std::ffi::OsString> {
    vec![
        "-na".into(),
        app.as_os_str().to_owned(),
        "--args".into(),
        "-e".into(),
        script.as_os_str().to_owned(),
        client.into(),
        meeting_id.into(),
    ]
}

/// Ghostty when it's installed (what the owner uses), else Terminal.app.
#[derive(Debug, Default)]
pub struct PreferredLauncher;

impl Launcher for PreferredLauncher {
    fn launch(&self, script: &Path, client: &str, meeting_id: &str) -> Result<(), TalkError> {
        let candidates: Vec<PathBuf> = GHOSTTY_PATHS.iter().map(PathBuf::from).collect();
        let Some(app) = pick_terminal(&candidates) else {
            return TerminalLauncher.launch(script, client, meeting_id);
        };
        let status = Command::new("/usr/bin/open")
            .args(ghostty_argv(&app, script, client, meeting_id))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_err(|_| TalkError::LaunchFailed)?;
        if status.success() {
            Ok(())
        } else {
            Err(TalkError::LaunchFailed)
        }
    }
}

/// Terminal.app through `/usr/bin/osascript`.
#[derive(Debug, Default)]
pub struct TerminalLauncher;

impl Launcher for TerminalLauncher {
    fn launch(&self, script: &Path, client: &str, meeting_id: &str) -> Result<(), TalkError> {
        let mut child = Command::new("/usr/bin/osascript")
            .arg("-e")
            .arg(APPLESCRIPT)
            .arg(script)
            .arg(client)
            .arg(meeting_id)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|_| TalkError::LaunchFailed)?;
        let started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let mut stderr = String::new();
                    if let Some(mut pipe) = child.stderr.take() {
                        use std::io::Read;
                        let _ = pipe.read_to_string(&mut stderr);
                    }
                    return classify_osascript(status.success(), &stderr);
                }
                Ok(None) if started.elapsed() < LAUNCH_TIMEOUT => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(TalkError::LaunchFailed);
                }
            }
        }
    }
}

/// Map an `osascript` result to a code. The stderr text is read only to find
/// the Automation-denied error number, then dropped (#372 D10).
///
/// # Errors
///
/// [`TalkError::AutomationDenied`] for `-1743`, otherwise
/// [`TalkError::LaunchFailed`].
pub fn classify_osascript(success: bool, stderr: &str) -> Result<(), TalkError> {
    if success {
        Ok(())
    } else if stderr.contains("-1743") {
        Err(TalkError::AutomationDenied)
    } else {
        Err(TalkError::LaunchFailed)
    }
}

/// The daemon's [`TalkControl`].
pub struct TalkService {
    db: Mutex<Db>,
    data_root: PathBuf,
    sessions: PathBuf,
    exe: Option<PathBuf>,
    launcher: Box<dyn Launcher>,
}

impl std::fmt::Debug for TalkService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TalkService(<redacted>)")
    }
}

impl TalkService {
    /// The real service: this binary, Terminal.app.
    #[must_use]
    pub fn new(db: Db, sessions: PathBuf) -> Self {
        let exe = std::env::current_exe().ok();
        Self::with_parts(db, sessions, exe, Box::new(PreferredLauncher))
    }

    /// Everything injected, for tests.
    #[must_use]
    pub fn with_parts(
        db: Db,
        sessions: PathBuf,
        exe: Option<PathBuf>,
        launcher: Box<dyn Launcher>,
    ) -> Self {
        let data_root = sessions.parent().unwrap_or(&sessions).to_path_buf();
        Self {
            db: Mutex::new(db),
            data_root,
            sessions,
            exe,
            launcher,
        }
    }

    /// The workspace directory.
    #[must_use]
    pub fn workspace(&self) -> PathBuf {
        self.data_root.join(WORKSPACE_DIR)
    }
}

impl TalkControl for TalkService {
    fn launch(&self, meeting_id: &str, client: TalkClient) -> Result<(), TalkError> {
        let exists = self
            .db
            .lock()
            .map_err(|_| TalkError::LaunchFailed)?
            .meetings()
            .get(meeting_id)
            .is_ok();
        if !exists {
            return Err(TalkError::NotFound);
        }
        let exe = self
            .exe
            .as_deref()
            .filter(|e| in_bundle(e))
            .ok_or(TalkError::NotBundled)?;
        let ws = self.workspace();
        if ![exe, self.sessions.as_path(), self.data_root.as_path()]
            .iter()
            .all(|p| path_is_safe(p))
        {
            return Err(TalkError::UnsupportedPath);
        }
        write_workspace(&ws, exe, &self.sessions).map_err(|_| TalkError::LaunchFailed)?;
        let outcome = self
            .launcher
            .launch(&ws.join(SCRIPT), client.script_arg(), meeting_id);
        crate::journal::record(&format!(
            "talk     : meeting {meeting_id} {} {}",
            client.script_arg(),
            outcome.map_or_else(|e| e.code(), |()| "launched")
        ));
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fotw_store::{DbKey, NewMeeting};
    use std::sync::Arc;

    #[derive(Default)]
    struct Recorded(Mutex<Vec<(PathBuf, String, String)>>);
    struct FakeLauncher(Arc<Recorded>, Result<(), TalkError>);
    impl Launcher for FakeLauncher {
        fn launch(&self, script: &Path, client: &str, id: &str) -> Result<(), TalkError> {
            self.0
                .0
                .lock()
                .unwrap()
                .push((script.to_owned(), client.to_owned(), id.to_owned()));
            self.1
        }
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fotw-talk-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn service(
        root: &Path,
        exe: Option<&str>,
        result: Result<(), TalkError>,
    ) -> (TalkService, String, Arc<Recorded>) {
        let mut db = Db::open_in_memory(&DbKey::from_bytes([3; 32])).unwrap();
        let id = db
            .meetings()
            .create(NewMeeting::new("dev", "UTC").title("Weekly"))
            .unwrap();
        let rec = Arc::new(Recorded::default());
        let s = TalkService::with_parts(
            db,
            root.join("sessions"),
            exe.map(PathBuf::from),
            Box::new(FakeLauncher(Arc::clone(&rec), result)),
        );
        (s, id, rec)
    }

    const BUNDLED: &str = "/Applications/Fly On The Wall.app/Contents/MacOS/fotwd";

    #[test]
    fn unsafe_paths_are_refused_and_spaces_are_fine() {
        assert!(path_is_safe(Path::new(
            "/Users/a/Library/Application Support/com.flyonthewall.fotw"
        )));
        for bad in ["/a'b", "/a\"b", "/a\\b", "/a\nb", "/a\tb"] {
            assert!(!path_is_safe(Path::new(bad)), "{bad:?}");
        }
    }

    #[test]
    fn the_prompt_has_no_shell_metacharacters_but_the_id() {
        for c in ['`', '\'', '"', '\\'] {
            assert!(!PROMPT.contains(c), "{c:?} in the prompt");
        }
        assert_eq!(PROMPT.matches('$').count(), 1);
        assert!(PROMPT.contains("$2"));
        assert!(
            PROMPT.contains("murmur-meetings get_meeting"),
            "the prompt names the server the config registers"
        );
    }

    #[test]
    fn the_script_quotes_paths_and_puts_the_prompt_before_the_variadic_flag() {
        let s = talk_script(
            Path::new(BUNDLED),
            Path::new("/Users/a/Library/Application Support/x/sessions"),
            Path::new("/Users/a/Library/Application Support/x/agent-workspace"),
        );
        assert!(s.starts_with("#!/bin/sh\n"));
        assert!(
            s.contains("cd '/Users/a/Library/Application Support/x/agent-workspace' || exit 1")
        );
        assert!(s.contains(
            "exec claude \"$P\" --mcp-config '/Users/a/Library/Application Support/x/agent-workspace/murmur-meetings.mcp.json'"
        ));
        assert!(s.contains(
            "-c 'mcp_servers.murmur-meetings.command=\"/Applications/Fly On The Wall.app/Contents/MacOS/fotwd\"'"
        ));
        assert!(s.contains(
            "args=[\"mcp\",\"/Users/a/Library/Application Support/x/sessions\",\"--client\",\"codex\"]'"
        ));
        assert!(
            s.find("\"$P\" --mcp-config").is_some(),
            "--mcp-config is variadic, so the prompt must precede it"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_script_is_valid_sh() {
        let d = tmp("sh");
        let p = d.join("talk.sh");
        std::fs::write(
            &p,
            talk_script(Path::new(BUNDLED), &d.join("s p"), &d.join("w s")),
        )
        .unwrap();
        let ok = Command::new("/bin/sh").arg("-n").arg(&p).status().unwrap();
        assert!(ok.success(), "sh -n rejected the generated script");
    }

    #[test]
    fn writing_the_workspace_removes_the_config_from_before_the_rename() {
        let d = tmp("old-config");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("flyonthewall.mcp.json"), "{}").unwrap();
        write_workspace(&d, Path::new(BUNDLED), &d.join("sessions")).unwrap();
        assert!(!d.join("flyonthewall.mcp.json").exists());
        assert!(d.join("murmur-meetings.mcp.json").exists());
    }

    #[test]
    fn the_mcp_config_names_this_binary_and_library_explicitly() {
        let v: serde_json::Value =
            serde_json::from_str(&mcp_config(Path::new(BUNDLED), Path::new("/lib/sess ions")))
                .unwrap();
        let s = &v["mcpServers"]["murmur-meetings"];
        assert_eq!(s["command"], BUNDLED);
        assert_eq!(
            s["args"],
            serde_json::json!(["mcp", "/lib/sess ions", "--client", "claude-code"])
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_workspace_holds_only_the_two_files_and_the_script_is_executable() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("ws");
        let ws = d.join("agent-workspace");
        write_workspace(&ws, Path::new(BUNDLED), &d.join("sessions")).unwrap();
        write_workspace(&ws, Path::new(BUNDLED), &d.join("sessions")).unwrap();
        let mut names: Vec<_> = std::fs::read_dir(&ws)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, [MCP_CONFIG, SCRIPT], "no temp files left behind");
        let mode = std::fs::metadata(ws.join(SCRIPT))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn osascript_results_map_to_codes() {
        assert_eq!(classify_osascript(true, ""), Ok(()));
        assert_eq!(
            classify_osascript(
                false,
                "execution error: Not authorized to send Apple events to Terminal. (-1743)"
            ),
            Err(TalkError::AutomationDenied)
        );
        assert_eq!(
            classify_osascript(false, "boom"),
            Err(TalkError::LaunchFailed)
        );
    }

    #[test]
    fn ghostty_is_launched_with_values_only_as_argv() {
        let argv = ghostty_argv(
            Path::new("/Applications/Ghostty.app"),
            Path::new("/x y/agent-workspace/talk.sh"),
            "claude",
            "01a2146d-2a43-7883-b2fe-38acf527d727",
        );
        assert_eq!(
            argv,
            [
                "-na",
                "/Applications/Ghostty.app",
                "--args",
                "-e",
                "/x y/agent-workspace/talk.sh",
                "claude",
                "01a2146d-2a43-7883-b2fe-38acf527d727",
            ]
            .map(std::ffi::OsString::from)
        );
    }

    #[test]
    fn the_terminal_is_ghostty_when_installed_else_terminal_app() {
        let d = tmp("pick");
        assert_eq!(pick_terminal(&[d.join("nope.app")]), None);
        let g = d.join("Ghostty.app");
        std::fs::create_dir_all(&g).unwrap();
        assert_eq!(pick_terminal(&[d.join("nope.app"), g.clone()]), Some(g));
    }

    #[test]
    fn the_applescript_takes_values_only_as_argv() {
        assert!(APPLESCRIPT.contains("on run argv"));
        assert!(APPLESCRIPT.contains("quoted form of (item 1 of argv)"));
        assert!(!APPLESCRIPT.contains("{"), "no format placeholders");
    }

    #[cfg(unix)]
    #[test]
    fn a_launch_writes_the_workspace_and_passes_exactly_three_argv() {
        let d = tmp("launch");
        let (s, id, rec) = service(&d, Some(BUNDLED), Ok(()));
        s.launch(&id, TalkClient::Codex).unwrap();
        let calls = rec.0.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, d.join("agent-workspace").join(SCRIPT));
        assert_eq!(calls[0].1, "codex");
        assert_eq!(calls[0].2, id);
        assert!(d.join("agent-workspace").join(MCP_CONFIG).is_file());
    }

    #[test]
    fn refusals_happen_before_anything_is_written_or_launched() {
        let d = tmp("refuse");
        let (s, _, rec) = service(&d, Some(BUNDLED), Ok(()));
        assert_eq!(
            s.launch("01a2146d-2a43-7883-b2fe-38acf527d727", TalkClient::Claude),
            Err(TalkError::NotFound)
        );
        let (s, id, _) = service(&d, Some("/Users/a/target/debug/fotwd"), Ok(()));
        assert_eq!(
            s.launch(&id, TalkClient::Claude),
            Err(TalkError::NotBundled)
        );
        let (s, id, _) = service(&d, None, Ok(()));
        assert_eq!(
            s.launch(&id, TalkClient::Claude),
            Err(TalkError::NotBundled)
        );
        #[cfg(unix)]
        {
            let (s, id, _) = service(&d, Some("/Apps/It's.app/Contents/MacOS/fotwd"), Ok(()));
            assert_eq!(
                s.launch(&id, TalkClient::Claude),
                Err(TalkError::UnsupportedPath)
            );
        }
        assert!(rec.0.lock().unwrap().is_empty());
        assert!(!d.join("agent-workspace").exists());
    }

    #[cfg(windows)]
    #[test]
    fn windows_refuses_talk_without_writing_a_workspace_or_launching() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let (service, id, recorded) = service(root.path(), Some(BUNDLED), Ok(()));
        let workspace = service.workspace();
        let error = write_workspace(
            &workspace,
            Path::new(BUNDLED),
            &root.path().join("sessions"),
        );
        assert_eq!(
            error.map_err(|e| e.kind()),
            Err(std::io::ErrorKind::Unsupported)
        );
        assert_eq!(
            service.launch(&id, TalkClient::Claude),
            Err(TalkError::NotBundled)
        );
        assert!(recorded.0.lock().is_ok_and(|calls| calls.is_empty()));
        assert!(!workspace.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_denied_automation_is_reported() {
        let d = tmp("denied");
        let (s, id, _) = service(&d, Some(BUNDLED), Err(TalkError::AutomationDenied));
        assert_eq!(
            s.launch(&id, TalkClient::Claude),
            Err(TalkError::AutomationDenied)
        );
    }
}
