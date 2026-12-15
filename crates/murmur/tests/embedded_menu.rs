//! The dictation menu as a host app embeds it (docs/specs/MURMUR_MERGE.md
//! D7), built from real `muda` items. AppKit menus need the main thread, so
//! this runs without the test harness.

#[cfg(target_os = "macos")]
fn main() {
    use murmur::platform::macos::menu_outline;
    use murmur::platform::macos_embed::{Clicks, PREFIX};

    let dir = tempfile::tempdir().unwrap();
    let standalone = menu_outline(false, dir.path()).unwrap();
    let embedded = menu_outline(true, dir.path()).unwrap();
    assert!(standalone.len() > 20, "the real menu was built");

    for action in [
        "copy",
        "history_review",
        "history_enable",
        "history_disable",
    ] {
        assert!(
            embedded
                .iter()
                .any(|(_, id, _)| id == &format!("{PREFIX}{action}"))
        );
    }

    // Every item, in the same order, except exactly the one the host app
    // owns. Launch at login is not offered at all (D10).
    let hosts = |text: &str| text == "Quit Murmur";
    assert!(
        standalone
            .iter()
            .all(|(_, id, text)| id != "open_at_login" && !text.contains("login")),
        "no login item is built"
    );
    let shape = |lines: &[(usize, String, String)]| -> Vec<(usize, String)> {
        lines
            .iter()
            .map(|(depth, _, text)| (*depth, text.clone()))
            .collect()
    };
    let removed: Vec<&str> = standalone
        .iter()
        .filter(|(_, _, text)| hosts(text))
        .map(|(_, id, _)| id.as_str())
        .collect();
    assert_eq!(removed, ["quit"]);
    let kept: Vec<_> = standalone
        .iter()
        .filter(|(_, _, text)| !hosts(text))
        .cloned()
        .collect();
    assert_eq!(shape(&embedded), shape(&kept));

    for name in ["cancel", "copy", "setup", "shortcut_help"] {
        assert!(
            embedded
                .iter()
                .any(|(_, id, _)| id == &format!("{PREFIX}{name}")),
            "missing embedded menu item {name}"
        );
    }

    // Every embedded id carries the prefix the host forwards on, and is
    // otherwise the id the handlers match. Standalone ids are unchanged.
    for ((_, id, text), (_, plain, _)) in embedded.iter().zip(&kept) {
        let name = id
            .strip_prefix(PREFIX)
            .unwrap_or_else(|| panic!("{text:?} has id {id:?}, without {PREFIX:?}"));
        assert!(!plain.starts_with(PREFIX), "{plain:?} is standalone");
        // Labels nothing matches on are numbered per build.
        if !name.starts_with('_') {
            assert_eq!(name, plain, "{text:?}");
        }
    }

    // A real click on an embedded item lands on the process-wide receiver.
    // Dictation must leave it there for the host, which owns that receiver,
    // and act only on what the host forwards.
    let menu = muda::Submenu::with_id(format!("{PREFIX}menu"), "Dictation", true);
    let start = muda::MenuItem::with_id(format!("{PREFIX}start"), "Start dictation", true, None);
    menu.append(&start).unwrap();
    let (forward, forwarded) = std::sync::mpsc::channel();
    let clicks = Clicks::Forwarded(forwarded);
    {
        use muda::ContextMenu as _;
        use objc2::runtime::{AnyObject, Sel};
        let ns_menu = menu.ns_menu().cast::<AnyObject>();
        // `ns_menu` is the live NSMenu behind `menu`, on the main thread.
        // Send its first item's own action to its own target, as AppKit
        // does when the item is chosen.
        unsafe {
            let item: *mut AnyObject = objc2::msg_send![ns_menu, itemAtIndex: 0isize];
            let action: Option<Sel> = objc2::msg_send![item, action];
            let target: *mut AnyObject = objc2::msg_send![item, target];
            let action = action.expect("the item has an action");
            assert!(!target.is_null(), "the item has a target");
            let _: *mut AnyObject =
                objc2::msg_send![target, performSelector: action, withObject: item];
        }
    }
    assert_eq!(
        clicks.next(),
        None,
        "the global receiver is not dictation's"
    );
    let event = muda::MenuEvent::receiver()
        .try_recv()
        .expect("the click is still there for the host");
    assert_eq!(event.id.0, format!("{PREFIX}start"));
    forward.send(event.id).unwrap();
    assert_eq!(clicks.next().as_deref(), Some("start"));

    println!("embedded menu: ok ({} items)", embedded.len());
}

#[cfg(not(target_os = "macos"))]
fn main() {}
