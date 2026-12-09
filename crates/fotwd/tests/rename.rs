//! The product is named Murmur (docs/specs/MURMUR_MERGE.md D3, D14). Its
//! former name may appear only where `docs/rename-allowlist.txt` says, each
//! entry with a reason, so a new user-visible use of the old name fails here.

use std::path::Path;
use std::process::Command;

/// Spelled in pieces so this file is not itself a match.
fn old_name() -> String {
    ["Fly", "On", "The", "Wall"].concat()
}

/// A use of the old name that is not the product's name, allowed anywhere:
/// the development signing identity, which is part of the app's identity and
/// never changes (D2).
fn identity_uses(old: &str) -> [String; 1] {
    [format!("{old} Dev")]
}

fn root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// `(entry, reason)` per line. An entry ending in `/` covers a directory.
fn allowlist() -> Vec<(String, String)> {
    std::fs::read_to_string(root().join("docs/rename-allowlist.txt"))
        .expect("docs/rename-allowlist.txt exists")
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
        .map(|line| {
            let (entry, reason) = line
                .split_once(" :: ")
                .unwrap_or_else(|| panic!("`{line}` needs `path :: reason`"));
            (entry.trim().to_owned(), reason.trim().to_owned())
        })
        .collect()
}

fn covers(entry: &str, path: &str) -> bool {
    if entry.ends_with('/') {
        path.starts_with(entry)
    } else {
        path == entry
    }
}

/// Tracked files that still name the product by its old name.
fn files_with_old_name() -> Vec<String> {
    let old = old_name();
    let listed = Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(root())
        .output()
        .expect("git runs");
    assert!(listed.status.success(), "git ls-files failed");
    let mut hits = Vec::new();
    for path in String::from_utf8(listed.stdout).unwrap().split('\0') {
        if path.is_empty() || path == "docs/rename-allowlist.txt" {
            continue;
        }
        // Binary files are not text anyone reads.
        let Ok(text) = std::fs::read_to_string(root().join(path)) else {
            continue;
        };
        let mut text = text;
        for allowed in identity_uses(&old) {
            text = text.replace(&allowed, "");
        }
        if text.contains(&old) {
            hits.push(path.to_owned());
        }
    }
    hits
}

#[test]
fn the_old_name_appears_only_where_the_allowlist_says() {
    let allow = allowlist();
    let stray: Vec<_> = files_with_old_name()
        .into_iter()
        .filter(|path| !allow.iter().any(|(entry, _)| covers(entry, path)))
        .collect();
    assert!(
        stray.is_empty(),
        "these files name the product {}; say Murmur, or add them to \
         docs/rename-allowlist.txt with a reason: {stray:#?}",
        old_name()
    );
}

#[test]
fn every_allowlist_entry_has_a_reason_and_is_still_needed() {
    let hits = files_with_old_name();
    for (entry, reason) in allowlist() {
        assert!(reason.len() >= 10, "`{entry}` needs a real reason");
        assert!(
            hits.iter().any(|path| covers(&entry, path)),
            "`{entry}` no longer names the old product; remove it from the allowlist"
        );
    }
}

#[test]
fn the_readme_names_the_old_product_once_as_the_former_name() {
    let old = old_name();
    let readme = std::fs::read_to_string(root().join("README.md")).unwrap();
    let mut text = readme.clone();
    for allowed in identity_uses(&old) {
        text = text.replace(&allowed, "");
    }
    let lines: Vec<_> = text.lines().filter(|line| line.contains(&old)).collect();
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(lines[0].to_lowercase().contains("formerly"), "{}", lines[0]);
    assert!(readme.starts_with("# Murmur"), "the README is Murmur's");
}

#[test]
fn the_bundle_is_named_murmur_and_keeps_its_identity() {
    let plist = std::fs::read_to_string(root().join("packaging/Info.plist")).unwrap();
    let value = |key: &str| {
        let after = plist
            .split(&format!("<key>{key}</key>"))
            .nth(1)
            .unwrap_or_else(|| panic!("Info.plist has {key}"));
        after
            .split("<string>")
            .nth(1)
            .and_then(|rest| rest.split("</string>").next())
            .unwrap()
            .to_owned()
    };
    assert_eq!(value("CFBundleName"), "Murmur");
    assert_eq!(value("CFBundleDisplayName"), "Murmur");
    // D2: the identity does not move with the name.
    assert_eq!(value("CFBundleIdentifier"), "com.flyonthewall.fotw");
    assert_eq!(value("CFBundleExecutable"), "fotwd");
    for key in [
        "NSAudioCaptureUsageDescription",
        "NSMicrophoneUsageDescription",
        "NSAppleEventsUsageDescription",
        "NSCalendarsFullAccessUsageDescription",
    ] {
        assert!(value(key).starts_with("Murmur "), "{key}: {}", value(key));
    }
    let microphone = value("NSMicrophoneUsageDescription").to_lowercase();
    assert!(
        microphone.contains("meeting") && microphone.contains("dictat"),
        "the microphone is used for both: {microphone}"
    );
    // D15: dictation's grants need no Info.plist key.
    for absent in [
        "NSInputMonitoringUsageDescription",
        "NSAccessibilityUsageDescription",
    ] {
        assert!(!plist.contains(absent), "{absent} must not be added");
    }
}

#[test]
fn the_web_ui_is_titled_murmur_and_lists_meetings() {
    let page = std::fs::read_to_string(root().join("crates/fotw-web/ui/index.html")).unwrap();
    assert!(page.contains("<title>Murmur</title>"));
    assert!(page.contains("<h1>Murmur</h1>"));
    // The list has no visible heading; "Meetings" is its accessible name.
    assert!(
        page.contains(r#"<nav id="list" aria-label="Meetings">"#),
        "the meeting list is named Meetings"
    );
}

#[test]
fn links_point_at_the_renamed_repository() {
    let old = format!("nolanmak/{}", old_name());
    let listed = Command::new("git")
        .args(["grep", "-l", &old, "--", ".", ":!docs/specs"])
        .current_dir(root())
        .output()
        .expect("git runs");
    let files = String::from_utf8_lossy(&listed.stdout);
    assert!(files.trim().is_empty(), "still linking to {old}: {files}");
    let manifest = std::fs::read_to_string(root().join("Cargo.toml")).unwrap();
    assert!(manifest.contains(r#"repository = "https://github.com/nolanmak/Murmur""#));
}

/// The app icon and the web favicon are Murmur's speaker, drawn for this
/// project, not the fly they replaced; and nothing still credits the fly.
#[test]
fn the_icons_are_the_murmur_speaker() {
    let app = std::fs::read_to_string(root().join("packaging/AppIcon.svg")).unwrap();
    let favicon = std::fs::read_to_string(root().join("crates/fotw-web/ui/favicon.svg")).unwrap();
    // The fly's outline begins with this command; the speaker has none of it.
    let fly = "m230.885 20.055";
    for (name, svg) in [("AppIcon.svg", &app), ("favicon.svg", &favicon)] {
        assert!(!svg.contains(fly), "{name} still draws the fly");
        assert!(svg.contains("speaker with three sound waves"), "{name}");
    }
    // One drawing: the favicon is the app icon without its tile.
    fn glyph(svg: &str) -> Vec<&str> {
        svg.lines()
            .filter(|l| l.contains("<path") || l.contains("<g ") || l.contains("</g>"))
            .map(str::trim)
            .collect()
    }
    assert_eq!(glyph(&app), glyph(&favicon));
    for notice in [
        "NOTICE",
        "packaging/licenses/about.hbs",
        "THIRD_PARTY_NOTICES.md",
    ] {
        let text = std::fs::read_to_string(root().join(notice)).unwrap();
        assert!(
            !text.contains("Delapouite"),
            "{notice} still credits the fly"
        );
    }
}
