//! The `murmur` CLI ships inside the recorder app, where dictation already
//! runs in the app's own process (docs/specs/MURMUR_MERGE.md D12). `murmur
//! run` there must not start a second shell.

use murmur::bundle::{APP_BUNDLE_ID, RUN_IN_APP, identifier, run_redirect};
use std::path::{Path, PathBuf};

fn bundle(dir: &Path, name: &str, id: &str) -> PathBuf {
    let macos = dir.join(name).join("Contents/MacOS");
    std::fs::create_dir_all(&macos).unwrap();
    std::fs::write(
        dir.join(name).join("Contents/Info.plist"),
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>\n\
             \t<key>CFBundleName</key>\n\t<string>Whatever</string>\n\
             \t<key>CFBundleIdentifier</key>\n\t<string>{id}</string>\n\
             \t<key>CFBundleExecutable</key>\n\t<string>murmur</string>\n</dict>\n</plist>\n"
        ),
    )
    .unwrap();
    let exe = macos.join("murmur");
    std::fs::write(&exe, "").unwrap();
    exe
}

#[test]
fn run_inside_the_app_bundle_says_to_open_the_app() {
    let dir = tempfile::tempdir().unwrap();
    // The identifier decides, not the bundle's name or path.
    let exe = bundle(dir.path(), "Anything.app", APP_BUNDLE_ID);
    assert_eq!(identifier(&exe).as_deref(), Some("com.flyonthewall.fotw"));
    assert_eq!(run_redirect(&exe), Some(RUN_IN_APP));
    assert_eq!(
        RUN_IN_APP,
        "Dictation runs inside the app. Open it instead."
    );
}

#[test]
fn run_in_the_old_standalone_bundle_still_runs() {
    let dir = tempfile::tempdir().unwrap();
    let exe = bundle(dir.path(), "Murmur.app", "com.shipsystems.texttospeech");
    assert_eq!(
        identifier(&exe).as_deref(),
        Some("com.shipsystems.texttospeech")
    );
    assert_eq!(run_redirect(&exe), None);
}

#[test]
fn run_outside_any_bundle_still_runs() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("target/debug/murmur");
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::write(&exe, "").unwrap();
    assert_eq!(identifier(&exe), None);
    assert_eq!(run_redirect(&exe), None);
    // A folder that merely looks like a bundle but has no readable
    // identifier is not the app either.
    let broken = dir.path().join("Broken.app/Contents/MacOS");
    std::fs::create_dir_all(&broken).unwrap();
    std::fs::write(broken.join("../Info.plist"), "<plist><dict/></plist>").unwrap();
    assert_eq!(run_redirect(&broken.join("murmur")), None);
}

#[test]
fn a_file_deeper_in_a_bundle_belongs_to_that_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let exe = bundle(dir.path(), "Murmur.app", "com.shipsystems.texttospeech");
    let deep = exe.parent().unwrap().join("../Helpers/tool");
    assert_eq!(
        identifier(&deep).as_deref(),
        Some("com.shipsystems.texttospeech")
    );
}

#[test]
fn app_bundle_is_the_app_folder_around_the_executable() {
    use murmur::bundle::app_bundle;
    assert_eq!(
        app_bundle(Path::new("/Apps/Murmur.app/Contents/MacOS/murmur")),
        Some(PathBuf::from("/Apps/Murmur.app"))
    );
    assert_eq!(app_bundle(Path::new("/repo/target/debug/murmur")), None);
}
