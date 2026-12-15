//! Test support for crates that drive `fotw-speechd-fake` (feature `testing`).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// `target/<profile>/fotw-speechd-fake[.exe]`, up to date with its source.
///
/// Cargo builds a dependency's binaries only for that crate's own tests, so a
/// test elsewhere finds whatever fake an earlier build left behind, which can
/// predate the protocol it is testing. This asks cargo to build it once per
/// test process, with the test binary's own profile; cargo makes that a
/// no-op when the fake is already fresh.
///
/// With `FOTW_SPEECHD_FAKE_BIN` set, that prebuilt fake is used instead, made
/// absolute, and cargo is not run: for test binaries run where there is no cargo or
/// source build, such as a test archive built on another machine. On Windows
/// it must name the `.exe`. Whoever sets it is responsible for the fake
/// matching the tests.
///
/// # Panics
/// If `FOTW_SPEECHD_FAKE_BIN` names no file (or, on Windows, no `.exe`), if
/// cargo cannot build the fake, or if the test binary is not where cargo puts
/// test binaries (`target/<profile>/deps/`).
pub fn fake_helper() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        if let Some(prebuilt) = std::env::var_os("FOTW_SPEECHD_FAKE_BIN") {
            return prebuilt_fake(prebuilt, cfg!(windows));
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
        // `.exe` on Windows, nothing elsewhere: cargo names binaries that way.
        let path = profile_dir.join(format!("fotw-speechd-fake{}", std::env::consts::EXE_SUFFIX));
        assert!(path.is_file(), "no fake helper at {}", path.display());
        path
    })
    .clone()
}

/// The `FOTW_SPEECHD_FAKE_BIN` override, checked to be the file that will run.
fn prebuilt_fake(prebuilt: std::ffi::OsString, windows: bool) -> PathBuf {
    // Absolute, so a bare name is not looked up on PATH when spawned.
    let path = std::path::absolute(PathBuf::from(prebuilt))
        .expect("FOTW_SPEECHD_FAKE_BIN as an absolute path");
    // Windows runs `<path>.exe` in place of an extensionless path when that
    // exists, so the file checked below would not be the one spawned.
    assert!(
        !windows
            || path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("exe")),
        "FOTW_SPEECHD_FAKE_BIN must name an .exe on Windows: {}",
        path.display()
    );
    assert!(
        path.is_file(),
        "FOTW_SPEECHD_FAKE_BIN names no file: {}",
        path.display()
    );
    path
}

#[cfg(test)]
mod tests {
    use super::prebuilt_fake;
    use std::path::{Path, PathBuf};

    /// A fresh directory per test, removed when the test ends.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(test: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("fotw-prebuilt-fake-{}-{test}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self, name: &str) -> PathBuf {
            let file = self.0.join(name);
            std::fs::write(&file, b"").unwrap();
            file
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    #[should_panic(expected = "must name an .exe")]
    fn on_windows_a_prebuilt_fake_without_exe_is_refused() {
        // Were `fotw-speechd-fake.exe` beside it, Windows would run that.
        let scratch = Scratch::new("without-exe");
        prebuilt_fake(scratch.file("fotw-speechd-fake").into(), true);
    }

    #[test]
    fn on_windows_a_prebuilt_fake_exe_is_used_as_named() {
        let scratch = Scratch::new("exe");
        let file = scratch.file("Fotw-Speechd-Fake.EXE");
        assert_eq!(prebuilt_fake(file.clone().into(), true), file);
    }

    #[test]
    fn elsewhere_an_extensionless_prebuilt_fake_is_used_as_named() {
        let scratch = Scratch::new("extensionless");
        let file = scratch.file("fotw-speechd-fake");
        assert_eq!(prebuilt_fake(file.clone().into(), false), file);
    }

    #[test]
    #[should_panic(expected = "names no file")]
    fn a_missing_prebuilt_fake_is_refused() {
        let scratch = Scratch::new("missing");
        prebuilt_fake(scratch.path().join("fotw-speechd-fake.exe").into(), true);
    }
}
