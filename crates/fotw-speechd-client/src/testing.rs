//! Test support for crates that drive `fotw-speechd-fake` (feature `testing`).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// `target/<profile>/fotw-speechd-fake`, up to date with its source (unless
/// `FOTW_SPEECHD_FAKE_BIN` overrides it, below).
///
/// Cargo builds a dependency's binaries only for that crate's own tests, so a
/// test elsewhere finds whatever fake an earlier build left behind, which can
/// predate the protocol it is testing. This asks cargo to build it once per
/// test process, with the test binary's own profile; cargo makes that a
/// no-op when the fake is already fresh.
///
/// With `FOTW_SPEECHD_FAKE_BIN` set, that prebuilt fake is used as-is and cargo
/// is not run: for test binaries run where there is no cargo or source build,
/// such as a test archive built on another machine. Whoever sets it is
/// responsible for the fake matching the tests.
///
/// # Panics
/// If `FOTW_SPEECHD_FAKE_BIN` names no file, if cargo cannot build the fake, or
/// if the test binary is not where cargo puts test binaries
/// (`target/<profile>/deps/`).
pub fn fake_helper() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        if let Some(prebuilt) = std::env::var_os("FOTW_SPEECHD_FAKE_BIN") {
            // Absolute, so a bare name is not looked up on PATH when spawned.
            let path = std::path::absolute(PathBuf::from(prebuilt))
                .expect("FOTW_SPEECHD_FAKE_BIN as an absolute path");
            assert!(
                path.is_file(),
                "FOTW_SPEECHD_FAKE_BIN names no file: {}",
                path.display()
            );
            return path;
        }
        let exe = std::env::current_exe().expect("the test binary's path");
        let profile_dir = exe
            .parent()
            .and_then(Path::parent)
            .expect("a test binary under target/<profile>/deps/");
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut build = Command::new(cargo);
        build.args([
            "build",
            "--quiet",
            "-p",
            "fotw-speechd-client",
            "--bin",
            "fotw-speechd-fake",
        ]);
        match profile_dir.file_name().and_then(|name| name.to_str()) {
            Some("debug") | None => {}
            Some("release") => {
                build.arg("--release");
            }
            Some(profile) => {
                build.args(["--profile", profile]);
            }
        }
        let status = build.status().expect("run cargo");
        assert!(status.success(), "could not build fotw-speechd-fake");
        let path = profile_dir.join("fotw-speechd-fake");
        assert!(path.is_file(), "no fake helper at {}", path.display());
        path
    })
    .clone()
}
