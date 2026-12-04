use murmur::capture::CaptureProvider;
use murmur::speech::{Provider, Selection, Settings};

#[test]
fn streaming_selection_has_no_implicit_second_provider() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("speech.json");
    let mut settings = Settings::default();
    settings.select(Provider::LocalStreaming);
    settings.save(&path).unwrap();
    let selection = Selection::load(Ok(path));

    for offline_all in [false, true] {
        let route = selection
            .capture_provider_with_privacy(offline_all, || {
                panic!("local streaming must not request cloud credentials")
            })
            .unwrap();
        assert!(matches!(
            route,
            CaptureProvider::Streaming { fallback: None, .. }
        ));
    }
}

#[test]
fn cloud_only_requires_credentials_but_explicit_backup_can_run_locally() {
    let mut settings = Settings::default();
    let unavailable = || Err("fixture: cloud unavailable".into());
    assert!(matches!(
        settings.capture_provider(unavailable),
        Err(error) if error == "fixture: cloud unavailable"
    ));

    settings.select(Provider::DeepgramThenWhisper);
    assert!(matches!(
        settings.capture_provider(unavailable),
        Ok(CaptureProvider::Local(_))
    ));
}

#[test]
fn desktop_help_describes_this_platform() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_murmur"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains(match std::env::consts::OS {
        "macos" => "Hold Control to dictate; release to insert; Esc cancels.",
        "linux" => "Start, Stop, Cancel, Copy transcript",
        _ => "Desktop dictation is unavailable",
    }));
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[test]
fn unsupported_desktop_fails_before_capture() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_murmur"))
        .arg("run")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("Desktop dictation is unavailable")
    );
}
