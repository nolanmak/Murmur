//! #446: this crate was imported from the Murmur repository, whose name the
//! merged repository takes over. A reference left in the old form would then
//! point at an unrelated issue, so none may remain.

use std::path::{Path, PathBuf};

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().filter_map(Result::ok) {
        let path = entry.path();
        let name = entry.file_name();
        if path.is_dir() {
            if name != "target" && name != ".git" {
                files(&path, out);
            }
        } else {
            out.push(path);
        }
    }
}

/// `Murmur #12` or `Murmur#12`: an issue number in the old tracker.
fn old_tracker_reference(line: &str) -> bool {
    line.match_indices("Murmur").any(|(at, word)| {
        let rest = line[at + word.len()..].trim_start_matches(' ');
        rest.strip_prefix('#')
            .is_some_and(|n| n.starts_with(|c: char| c.is_ascii_digit()))
    })
}

#[test]
fn no_reference_points_at_the_old_murmur_tracker() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut all = Vec::new();
    files(root, &mut all);
    files(&root.join("../../docs/dictation"), &mut all);
    let this_file = Path::new(file!()).file_name().unwrap();
    let mut found = Vec::new();
    for path in all {
        if path.file_name() == Some(this_file) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue; // binary
        };
        for (number, line) in text.lines().enumerate() {
            let old_url = ["issues", "pull"]
                .iter()
                .any(|kind| line.contains(&format!("github.com/nolanmak/Murmur/{kind}/")));
            if old_url || old_tracker_reference(line) {
                found.push(format!("{}:{}", path.display(), number + 1));
            }
        }
    }
    assert!(
        found.is_empty(),
        "write these as nolanmak/murmur-deprecated#N: {found:#?}"
    );
}

#[test]
fn the_reference_check_recognises_both_old_forms() {
    assert!(old_tracker_reference("see Murmur #101 for the gate"));
    assert!(old_tracker_reference("(Murmur#99)"));
    assert!(!old_tracker_reference("Murmur is a dictation app"));
    assert!(!old_tracker_reference("nolanmak/murmur-deprecated#101"));
    assert!(!old_tracker_reference("fixed in #446"));
}
