//! Which app bundle an executable sits in (docs/specs/MURMUR_MERGE.md D12,
//! D13). Plain file reads, so it works for any path, not only this process.

use std::path::Path;

/// The recorder app's bundle identifier, which the merged app keeps.
pub const APP_BUNDLE_ID: &str = "com.flyonthewall.fotw";

/// What `murmur run` prints inside the app bundle.
pub const RUN_IN_APP: &str = "Dictation runs inside the app. Open it instead.";

/// The `CFBundleIdentifier` of the innermost bundle containing `path`, read
/// from its XML `Contents/Info.plist`. `None` outside a bundle, or when the
/// plist is missing, binary or names no identifier.
#[must_use]
pub fn identifier(path: &Path) -> Option<String> {
    // Lexical: the path may hold `..`, and a symlink's own target is what
    // the caller passed.
    let mut clean = std::path::PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                clean.pop();
            }
            std::path::Component::CurDir => {}
            other => clean.push(other),
        }
    }
    let contents = clean
        .ancestors()
        .skip(1)
        .find(|dir| dir.file_name().is_some_and(|name| name == "Contents"))?;
    let plist = std::fs::read_to_string(contents.join("Info.plist")).ok()?;
    let after = plist.split("<key>CFBundleIdentifier</key>").nth(1)?;
    let value = after.split("<string>").nth(1)?.split("</string>").next()?;
    let value = value.trim();
    // The value must directly follow its key.
    let between = after.split("<string>").next()?;
    (between.trim().is_empty() && !value.is_empty()).then(|| value.to_owned())
}

/// The message `murmur run` prints instead of running, when `exe` is the
/// CLI inside the recorder app: dictation already runs in the app's own
/// process there. The identifier decides, not the path, so the standalone
/// old-identity bundle still runs.
#[must_use]
pub fn run_redirect(exe: &Path) -> Option<&'static str> {
    (identifier(exe).as_deref() == Some(APP_BUNDLE_ID)).then_some(RUN_IN_APP)
}

/// The `.app` bundle containing `executable`, if it is `X.app/Contents/MacOS/<exe>`.
#[must_use]
pub fn app_bundle(executable: &Path) -> Option<std::path::PathBuf> {
    let macos = executable.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    (macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && bundle.extension()? == "app")
        .then(|| bundle.to_path_buf())
}
