//! nolanmak/murmur-deprecated#112: CLI entry points, through the built binary.
use std::{
    io::Write,
    process::{Command, Stdio},
};

fn murmur(args: &[&str], stdin: &str, home: &std::path::Path) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_murmur"))
        .args(args)
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn mcp_serves_line_delimited_json_rpc_over_stdio() {
    let home = tempfile::tempdir().unwrap();
    let out = murmur(
        &["mcp"],
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"session_history\",\"arguments\":{\"agent\":\"codex\",\"id\":\"01a215a1-b6f1-77a3-be28-54e40869e9b2\"}}}\n",
        home.path(),
    );
    assert!(out.status.success());
    let lines: Vec<serde_json::Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["result"]["tools"][0]["name"], "speak");
    let history: serde_json::Value =
        serde_json::from_str(lines[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(history["messages"], serde_json::json!([]));
}

#[test]
fn speak_refuses_bad_input_before_playback() {
    let home = tempfile::tempdir().unwrap();
    let out = murmur(&["speak", "--speed", "3", "--text", "hi"], "", home.path());
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("speed"));
    let out = murmur(&["speak"], "   ", home.path());
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("empty"));
}

#[test]
fn piped_speech_text_is_read_in_full() {
    // nolanmak/murmur-deprecated#123: no 64 KB stdin limit.
    let text = "x".repeat(200 * 1024);
    assert_eq!(
        murmur::agent::cli::read_text(std::io::Cursor::new(text.clone())).unwrap(),
        text
    );
}

#[test]
fn audiobook_refuses_bad_input_before_any_synthesis() {
    let home = tempfile::tempdir().unwrap();
    let out = murmur(&["audiobook"], "", home.path());
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Usage: murmur audiobook"));
    let pdf = home.path().join("paper.pdf");
    std::fs::write(&pdf, b"%PDF").unwrap();
    let out = murmur(&["audiobook", pdf.to_str().unwrap()], "", home.path());
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("extract its text"));
    let empty = home.path().join("empty.md");
    std::fs::write(&empty, "```\ncode only\n```\n").unwrap();
    let out = murmur(&["audiobook", empty.to_str().unwrap()], "", home.path());
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("empty"));
    // Nothing was written to Downloads.
    assert!(!home.path().join("Downloads").exists());
}

#[test]
fn agent_voice_settings_are_saved_with_the_other_settings() {
    let home = tempfile::tempdir().unwrap();
    let out = murmur(&["agent", "voice", "system"], "", home.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("system"));
    let saved = std::fs::read_to_string(
        home.path()
            .join(if cfg!(target_os = "linux") {
                ".config/murmur"
            } else {
                "Library/Application Support/Murmur"
            })
            .join("agent-voice.json"),
    )
    .unwrap();
    assert!(saved.contains("\"system\""));
}

#[test]
fn removed_session_commands_are_gone() {
    // The separate-session agent (agentd, agent run/send/…) was removed:
    // voice goes to the session you are in (Control+Option dictation).
    let home = tempfile::tempdir().unwrap();
    for args in [
        &["agent", "run", "claude"][..],
        &["agent", "send", "hi"][..],
        &["agentd"][..],
    ] {
        let out = murmur(args, "", home.path());
        assert!(!out.status.success(), "{args:?}");
    }
}

#[test]
fn sessions_lists_native_ids_without_disclosing_content_or_following_links() {
    let home = tempfile::tempdir().unwrap();
    let id = "01a215a1-b6f1-77a3-be28-54e40869e9b2";
    for folder in [".codex/sessions/2026/11/25", ".claude/projects/project"] {
        let dir = home.path().join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        let prefix = if folder.contains("codex") {
            "rollout-date-"
        } else {
            ""
        };
        let file = dir.join(format!("{prefix}{id}.jsonl"));
        std::fs::write(&file, "private").unwrap();
        std::fs::write(dir.join(format!("{prefix}bad.jsonl")), "").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            &file,
            dir.join(format!(
                "{prefix}11a215a1-b6f1-77a3-be28-54e40869e9b2.jsonl"
            )),
        )
        .unwrap();
    }
    let out = murmur(&["agent", "sessions"], "", home.path());
    assert!(out.status.success());
    let rows = String::from_utf8(out.stdout).unwrap();
    assert_eq!(rows.matches(id).count(), 2);
    assert!(rows.contains("codex") && rows.contains("claude"));
    assert!(!rows.contains("private") && !rows.contains("bad") && !rows.contains("11a215"));
}

#[cfg(unix)]
#[test]
fn queue_targets_only_a_known_uuid_and_passes_literal_arguments() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".codex/sessions/2026/11/25");
    std::fs::create_dir_all(&dir).unwrap();
    let id = "01a215a1-b6f1-77a3-be28-54e40869e9b2";
    let fake = home.path().join("codex");
    std::fs::write(&fake, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$HOME/args\"\n").unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
    let args = home.path().join("args");
    let send = |target: &str| {
        Command::new(env!("CARGO_BIN_EXE_murmur"))
            .env("HOME", home.path())
            .env_remove("XDG_CONFIG_HOME")
            .env("PATH", home.path())
            .args(["agent", "send", target, "-hello; $HOME"])
            .output()
            .unwrap()
    };
    assert!(!send("../bad").status.success());
    assert!(!send(id).status.success());
    assert!(!args.exists());
    std::fs::write(dir.join(format!("rollout-date-{id}.jsonl")), "").unwrap();
    assert!(send(id).status.success());
    assert_eq!(
        std::fs::read_to_string(args).unwrap(),
        format!("queue\n--thread\n{id}\n--message=-hello; $HOME\n")
    );
}

#[test]
fn offline_all_refuses_external_turns_before_capture_or_launch() {
    let home = tempfile::tempdir().unwrap();
    let id = "01a215a1-b6f1-77a3-be28-54e40869e9b2";
    assert!(
        murmur(&["privacy", "offline-all"], "", home.path())
            .status
            .success()
    );
    for args in [&["agent", "send", id, "hi"][..], &["agent", "talk", id][..]] {
        let out = murmur(args, "", home.path());
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("Offline-all"));
    }
}

#[cfg(unix)]
#[test]
fn failed_delivery_does_not_echo_the_transcript_or_child_output() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let id = "01a215a1-b6f1-77a3-be28-54e40869e9b2";
    let dir = home.path().join(".codex/sessions/2026/11/25");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("rollout-date-{id}.jsonl")), "").unwrap();
    let fake = home.path().join("codex");
    std::fs::write(&fake, "#!/bin/sh\necho \"$@\" >&2\nexit 1\n").unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_murmur"))
        .env("HOME", home.path())
        .env_remove("XDG_CONFIG_HOME")
        .env("PATH", home.path())
        .args(["agent", "send", id, "private"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("private"));
}
