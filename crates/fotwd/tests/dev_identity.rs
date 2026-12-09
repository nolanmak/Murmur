//! Which local signing certificate `just dev-sign` uses. A new setup creates
//! "Murmur Dev". A Mac that already has the older "FlyOnTheWall Dev" keeps
//! it, because a different certificate is a different code identity to
//! macOS: every permission and keychain approval would have to be granted
//! again.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

/// Run the script with a fake `security` that prints `listing`.
fn identity(cert_dir: &Path, listing: Option<&str>) -> String {
    let bin = tempfile::tempdir().unwrap();
    let fake = bin.path().join("security");
    let body = match listing {
        Some(text) => format!(
            "#!/bin/sh\ncase \"$1\" in find-identity) printf '%s\\n' '{}';; esac\nexit 0\n",
            text.replace('\'', "'\\''")
        ),
        None => "#!/bin/sh\necho 'security must not run without a keychain' >&2\nexit 1\n".into(),
    };
    std::fs::write(&fake, body).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/dev-identity.sh");
    let out = Command::new("bash")
        .arg(script)
        .arg(cert_dir)
        .env("PATH", format!("{}:/usr/bin:/bin", bin.path().display()))
        .output()
        .expect("bash runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[test]
fn a_new_setup_creates_murmur_dev() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(identity(dir.path(), None), "Murmur Dev");
}

#[test]
fn an_existing_flyonthewall_dev_identity_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("fotw-dev.keychain-db"), "").unwrap();
    let listing = "Policy: Code Signing\n  Matching identities\n  1) F053048D4E1A3A44F6D90FEB2E87B2B3B6E33DF0 \"FlyOnTheWall Dev\"\n     1 identities found";
    assert_eq!(identity(dir.path(), Some(listing)), "FlyOnTheWall Dev");
}

#[test]
fn a_keychain_left_without_an_identity_starts_over_as_murmur_dev() {
    // What an interrupted first run leaves; dev-sign rebuilds it.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("fotw-dev.keychain-db"), "").unwrap();
    let listing = "Policy: Code Signing\n  Matching identities\n     0 identities found";
    assert_eq!(identity(dir.path(), Some(listing)), "Murmur Dev");
}

#[test]
fn a_keychain_already_on_murmur_dev_stays_on_it() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("fotw-dev.keychain-db"), "").unwrap();
    let listing = "  1) ABCDEF \"Murmur Dev\"\n     1 identities found";
    assert_eq!(identity(dir.path(), Some(listing)), "Murmur Dev");
}
