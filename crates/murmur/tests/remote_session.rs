//! Dictation stays off while this Mac is being controlled from another
//! machine. RustDesk forwards the remote keyboard's Control key, so without
//! this every hold of Control at the other end would also start a dictation
//! here and send this Mac's microphone to Deepgram for nothing.

use murmur::remote_session::{Process, RemoteControl, controlled_by};

fn process(path: &str, args: &[&str]) -> Process {
    Process {
        path: path.into(),
        args: args.iter().map(|a| (*a).to_owned()).collect(),
    }
}

const RUSTDESK: &str = "/Applications/RustDesk.app/Contents/MacOS/RustDesk";

#[test]
fn an_open_rustdesk_session_turns_dictation_off() {
    // RustDesk runs its connection manager only while someone is connected
    // to this Mac.
    let running = [
        process("/usr/sbin/cfprefsd", &["agent"]),
        process(RUSTDESK, &[]),
        process(RUSTDESK, &["--cm"]),
    ];
    assert_eq!(controlled_by(&running), Some(RemoteControl::RustDesk));
}

#[test]
fn rustdesk_waiting_for_connections_or_controlling_another_mac_does_not() {
    // The main process alone: either idle, or this is the Mac doing the
    // controlling, where dictating into the remote window is a feature.
    let running = [process(RUSTDESK, &[]), process(RUSTDESK, &["--server"])];
    assert_eq!(controlled_by(&running), None);
    assert_eq!(controlled_by(&[]), None);
}

#[test]
fn the_installed_service_build_and_a_renamed_bundle_count_too() {
    for path in [
        "/Applications/RustDesk.app/Contents/MacOS/rustdesk",
        "/Users/me/Applications/RustDesk 2.app/Contents/MacOS/RustDesk",
    ] {
        assert_eq!(
            controlled_by(&[process(path, &["--cm"])]),
            Some(RemoteControl::RustDesk),
            "{path}"
        );
    }
    // Another program that happens to take a `--cm` flag is not RustDesk.
    assert_eq!(
        controlled_by(&[process("/usr/local/bin/tool", &["--cm"])]),
        None
    );
}

#[test]
fn a_macos_screen_sharing_session_turns_dictation_off() {
    let running = [process(
        "/System/Library/CoreServices/RemoteManagement/screensharingd.bundle/Contents/MacOS/screensharingd",
        &[],
    )];
    assert_eq!(controlled_by(&running), Some(RemoteControl::ScreenSharing));
    // The always-running Remote Management agent is not a session.
    let agent = [process(
        "/System/Library/CoreServices/RemoteManagement/ARDAgent.app/Contents/MacOS/ARDAgent",
        &[],
    )];
    assert_eq!(controlled_by(&agent), None);
}

#[test]
fn the_message_names_the_reason() {
    assert_eq!(
        RemoteControl::RustDesk.message(),
        "Dictation is off while this Mac is controlled through RustDesk"
    );
    assert_eq!(
        RemoteControl::ScreenSharing.message(),
        "Dictation is off while this Mac is controlled through Screen Sharing"
    );
}

/// The real process list: this test's own process is in it, with its
/// arguments, so a RustDesk `--cm` process would be found the same way.
#[cfg(target_os = "macos")]
#[test]
fn the_live_process_list_includes_this_process_and_its_arguments() {
    let running = murmur::remote_session::running();
    let me = std::env::current_exe().unwrap().canonicalize().unwrap();
    let mine = running
        .iter()
        .find(|p| p.path.canonicalize().ok().as_ref() == Some(&me))
        .unwrap_or_else(|| panic!("{} not among {} processes", me.display(), running.len()));
    let expected: Vec<String> = std::env::args().skip(1).collect();
    assert_eq!(mine.args, expected);
    assert!(
        running.len() > 20,
        "only {} processes listed",
        running.len()
    );
}

#[test]
fn procargs_parsing_skips_the_path_padding_and_argv0() {
    use murmur::remote_session::parse_procargs;
    let mut buffer = 3i32.to_ne_bytes().to_vec();
    buffer.extend_from_slice(b"/Applications/RustDesk.app/Contents/MacOS/RustDesk\0\0\0\0");
    buffer.extend_from_slice(b"RustDesk\0--cm\0two words\0HOME=/Users/me\0");
    assert_eq!(parse_procargs(&buffer), ["--cm", "two words"]);
    // Truncated or empty buffers yield nothing rather than garbage.
    assert!(parse_procargs(&[]).is_empty());
    assert!(parse_procargs(&1i32.to_ne_bytes()).is_empty());
}
