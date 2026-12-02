#![cfg(target_os = "linux")]

use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

fn private_file(path: &Path, contents: &str) {
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn doctor(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_murmur"));
    command
        .env_clear()
        .env("HOME", home)
        .current_dir(home)
        .args(["doctor", "deepgram"]);
    command
}

#[test]
fn linux_credential_precedence_and_file_safety() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let default = home.join(".config/murmur/.env");
    let xdg = home.join("xdg/murmur/.env");
    let explicit = home.join("private.env");
    for file in [&default, &xdg] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
    }
    private_file(&home.join(".env"), "DEEPGRAM_API_KEY=fixture-cwd\n");
    let missing = doctor(home).output().unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("No Deepgram key"));

    private_file(&default, "DEEPGRAM_API_KEY=fixture-default\n");
    assert!(doctor(home).output().unwrap().status.success());
    assert!(
        doctor(home)
            .env("XDG_CONFIG_HOME", "relative")
            .output()
            .unwrap()
            .status
            .success()
    );

    private_file(&xdg, "DEEPGRAM_API_KEY='fixture-malformed\n");
    let check = || {
        let mut command = doctor(home);
        command.env("XDG_CONFIG_HOME", home.join("xdg"));
        command
    };
    let error = check().output().unwrap();
    assert!(!error.status.success());
    let diagnostic = String::from_utf8_lossy(&error.stderr);
    assert!(diagnostic.contains("Invalid .env syntax"));
    assert!(!diagnostic.contains("fixture-malformed"));

    assert!(
        !check()
            .env("FOTW_ENV_FILE", &explicit)
            .output()
            .unwrap()
            .status
            .success()
    );
    private_file(&explicit, "DEEPGRAM_API_KEY=fixture-explicit\n");
    assert!(
        check()
            .env("FOTW_ENV_FILE", &explicit)
            .output()
            .unwrap()
            .status
            .success()
    );
    fs::set_permissions(&explicit, fs::Permissions::from_mode(0o644)).unwrap();
    let output = check().env("FOTW_ENV_FILE", &explicit).output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("0600"));

    let output = check()
        .env("FOTW_ENV_FILE", &explicit)
        .env("DEEPGRAM_API_KEY", "fixture-process")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("via environment"));
    assert!(!stdout.contains("fixture-process"));

    let output = check()
        .env("DEEPGRAM_API_KEY", "invalid key")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Invalid Deepgram key"));
    assert!(!stderr.contains("invalid key"));
}

#[test]
fn rejects_blank_invalid_and_symlinked_file_keys() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let target = home.join("target.env");
    let link = home.join("link.env");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    private_file(&target, "DEEPGRAM_API_KEY=fixture-target\n");
    let output = doctor(home).env("FOTW_ENV_FILE", &link).output().unwrap();
    assert!(!output.status.success());

    for (contents, diagnostic) in [
        ("DEEPGRAM_API_KEY=\n", "No Deepgram key"),
        (
            "DEEPGRAM_API_KEY='fixture invalid'\n",
            "Invalid Deepgram key",
        ),
    ] {
        private_file(&target, contents);
        let output = doctor(home).env("FOTW_ENV_FILE", &target).output().unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(diagnostic), "{stderr}");
        assert!(!stderr.contains("fixture invalid"));
    }
}
