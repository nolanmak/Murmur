//! The `murmur` CLI in the app bundle must be signed under the app's own
//! identifier, or it is a different keychain principal than the app and
//! every agent session raises an approval dialog
//! (docs/specs/MURMUR_MERGE.md D12). `just verify-bundle` runs
//! `scripts/verify-bundle-cli.sh`; this pins what that check rejects.
#![cfg(target_os = "macos")]

use std::path::{Path, PathBuf};
use std::process::Command;

const ID: &str = "com.flyonthewall.fotw";

fn verify(app: &Path) -> std::process::Output {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/verify-bundle-cli.sh");
    Command::new("bash")
        .arg(script)
        .arg(app)
        .arg(ID)
        .output()
        .expect("bash runs")
}

/// An app folder whose `Contents/MacOS/murmur` is a real Mach-O.
fn app(dir: &Path) -> (PathBuf, PathBuf) {
    let app = dir.join("Test.app");
    let cli = app.join("Contents/MacOS/murmur");
    std::fs::create_dir_all(cli.parent().unwrap()).unwrap();
    std::fs::copy("/usr/bin/true", &cli).unwrap();
    (app, cli)
}

fn codesign(args: &[&str], file: &Path) {
    let out = Command::new("/usr/bin/codesign")
        .args(args)
        .arg(file)
        .output()
        .expect("codesign runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_cli_signed_under_the_apps_identifier_passes() {
    let dir = tempfile::tempdir().unwrap();
    let (app, cli) = app(dir.path());
    codesign(&["--force", "--sign", "-", "-i", ID], &cli);
    let out = verify(&app);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_cli_signed_under_another_identifier_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (app, cli) = app(dir.path());
    // What codesign does by default: the identifier comes from the file name.
    codesign(&["--force", "--sign", "-"], &cli);
    let out = verify(&app);
    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains(ID), "names the identifier it wanted: {said}");

    // A longer identifier that merely starts with the app's is still wrong.
    codesign(
        &["--force", "--sign", "-", "-i", "com.flyonthewall.fotw.cli"],
        &cli,
    );
    assert!(!verify(&app).status.success());
}

#[test]
fn an_unsigned_cli_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (app, cli) = app(dir.path());
    codesign(&["--remove-signature"], &cli);
    let out = verify(&app);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not signed"));
}

#[test]
fn a_bundle_without_the_cli_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (app, cli) = app(dir.path());
    std::fs::remove_file(cli).unwrap();
    let out = verify(&app);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("lacks"));
}
