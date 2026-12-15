//! Dictation's panics are contained with `catch_unwind`, which only works
//! while panics unwind (docs/specs/MURMUR_MERGE.md D11). `just lint` runs
//! `scripts/check-panic-strategy.sh`; this pins that the check really fails.

use std::path::Path;
use std::process::Command;

fn check(root: &Path) -> std::process::Output {
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/check-panic-strategy.sh");
    Command::new("bash")
        .arg(script)
        .arg(root)
        .output()
        .expect("bash runs")
}

#[test]
fn the_workspace_passes() {
    let out = check(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn an_abort_profile_fails_wherever_it_is_set() {
    for (file, text) in [
        ("Cargo.toml", "[profile.release]\npanic = \"abort\"\n"),
        ("crates/x/Cargo.toml", "[profile.dev]\npanic='abort'\n"),
        (
            ".cargo/config.toml",
            "[profile.release]\npanic   =   \"abort\"\n",
        ),
        (
            ".cargo/config.toml",
            "[build]\nrustflags = [\"-C\", \"panic=abort\"]\n",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        let out = check(dir.path());
        assert!(!out.status.success(), "{file}: {text}");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains(file), "names the file: {said}");
    }
}

#[test]
fn unwinding_and_unrelated_text_pass() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[profile.release]\npanic = \"unwind\"\n# never panic = \"abort\" here\n",
    )
    .unwrap();
    // Build output is not configuration.
    std::fs::create_dir_all(dir.path().join("target/debug")).unwrap();
    std::fs::write(
        dir.path().join("target/debug/Cargo.toml"),
        "panic = \"abort\"\n",
    )
    .unwrap();
    let out = check(dir.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
