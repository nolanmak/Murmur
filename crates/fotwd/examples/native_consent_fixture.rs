//! Owned AppKit consent + actual NativeHost/bridge, with capture forbidden.
#[cfg(target_os = "macos")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use fotw_shell::{HotkeyAction, HotkeyMap, MenuAction, Monotonic, SurfaceEvent, SurfaceHost};
    use fotw_web::RecorderControl;
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    };
    use std::time::{Duration, Instant};
    let output = std::path::PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or("usage: native_consent_fixture <owned-output-directory>")?,
    );
    std::fs::create_dir_all(&output)?;
    let lifecycle = fotw_shell::platform::macos::probe_application_events()?;
    assert!(
        lifecycle.reopen_queued_once
            && lifecycle.quit_queued_once
            && lifecycle.immediate_termination_cancelled
    );
    std::fs::write(output.join("lifecycle.txt"), format!("{lifecycle:#?}\n"))?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    for (name, event) in [
        (
            "menu",
            Some(SurfaceEvent::Menu(MenuAction::ToggleRecording)),
        ),
        (
            "hotkey",
            Some(SurfaceEvent::Chord(
                HotkeyMap::defaults()
                    .chord_for(HotkeyAction::ToggleRecording)
                    .unwrap(),
            )),
        ),
        ("detection-prompt", None),
        ("detection-not-now", None),
        ("detection-never", None),
    ] {
        let root = tempfile::Builder::new()
            .prefix("owned-consent-")
            .tempdir_in(&output)?;
        let gate = fotwd::native_bridge::RenderGate::new(Duration::from_secs(5));
        let configured = Arc::new(AtomicU64::new(0));
        let configured_worker = configured.clone();
        let rec = Arc::new(
            fotwd::recording::DaemonRecorder::with_parts(
                root.path().join("sessions"),
                runtime.handle().clone(),
                fotwd::session::SegmentTap::default(),
                fotwd::recording::ReadyTap::default(),
                Box::new(|| panic!("owned consent fixture must never open capture")),
                Box::new(move || {
                    configured_worker.fetch_add(1, Ordering::SeqCst);
                    fotwd::session::Transcription::Disabled
                }),
                Box::new(|_, _| None),
                Duration::from_secs(1),
                Duration::from_secs(5),
            )
            .with_start_visibility(gate.admission()),
        );
        let bridge = fotwd::native_bridge::RecorderBridge::spawn(rec.clone(), gate)?;
        let (actions, _receiver) = mpsc::sync_channel(4);
        let mut host = fotwd::native_host::NativeHost::new(
            bridge,
            HotkeyMap::defaults(),
            "Everyone must agree before this meeting is recorded.".into(),
            actions,
        );
        let began = Instant::now();
        while !host.view().menu.record.enabled {
            assert!(began.elapsed() < Duration::from_secs(5));
            host.tick(Monotonic::ZERO);
            std::thread::sleep(Duration::from_millis(10));
        }
        let _detection_sender = if let Some(event) = event {
            host.on_event(event, Monotonic::ZERO);
            None
        } else {
            use fotw_audio::activity::{ActivitySnapshot, AudioClient, InputDevice, Transport};
            let (input, sender) =
                fotwd::native_detection::NativeDetection::channel(fotwd::detect::DetectorConfig {
                    dwell: Duration::ZERO,
                    ..Default::default()
                });
            let preferences = fotwd::detection_preferences::DetectionPreferences::spawn(
                fotw_store::Db::open_in_memory(&fotw_store::DbKey::from_bytes([0x55; 32]))?,
                fotwd::audit::AuditLog::at(&root.path().join("sessions")),
            )?;
            host = host
                .with_detection(input)
                .with_detection_preferences(preferences);
            sender.try_send(fotwd::native_detection::ActivitySample {
                conference: None,
                calendar: None,
                captured_at_ns: fotw_audio::clock::host_ns(),
                snapshot: Ok(ActivitySnapshot {
                    clients: vec![
                        AudioClient::new(123, Some("us.zoom.xos"))
                            .with_input(true)
                            .with_output(true),
                    ],
                    default_input: Some(InputDevice::new(
                        "Synthetic input",
                        Transport::BuiltIn,
                        true,
                    )),
                }),
            })?;
            host.tick(Monotonic::ZERO);
            assert_eq!(host.view().prompt.as_ref().unwrap().app_key, "us.zoom.xos");
            Some(sender)
        };
        if matches!(name, "detection-not-now" | "detection-never") {
            let (choice, answer) = if name == "detection-never" {
                (
                    fotw_shell::PromptChoice::NeverForThisApp,
                    "never_for_this_app",
                )
            } else {
                (fotw_shell::PromptChoice::NotNow, "not_now")
            };
            fotw_shell::platform::macos::probe_decline_control(&mut host, choice, Monotonic::ZERO)?;
            host.on_event(SurfaceEvent::Menu(MenuAction::Quit), Monotonic::ZERO);
            let began = Instant::now();
            while !host.should_exit() {
                assert!(began.elapsed() < Duration::from_secs(5));
                host.tick(Monotonic::ZERO);
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(configured.load(Ordering::SeqCst), 0);
            let log = fotwd::audit::AuditLog::at(&root.path().join("sessions")).read()?;
            assert_eq!(log.len(), 1);
            assert!(matches!(&log[0].kind,
                fotwd::audit::AuditKind::DetectionDeclined {app, answer: actual}
                if app=="us.zoom.xos" && actual==answer));
            std::fs::write(
                output.join(format!("{name}.txt")),
                format!(
                    "actual_owned_dismissal_control=true\nnonactivating=true\naudit_answer={answer}\naudit_app=us.zoom.xos\nconfiguration_calls=0\ncapture_calls=0\nshutdown_drained=true\n"
                ),
            )?;
            continue;
        }
        let probe =
            fotw_shell::platform::macos::probe_consent_controls(&mut host, Monotonic::ZERO)?;
        assert!(
            probe.nonactivating
                && probe.on_screen
                && probe.unchecked_start_disabled
                && probe.unchecked_click_blocked
                && probe.acknowledgement_delivered
                && probe.acknowledged_start_enabled
                && probe.start_response_acknowledged
                && probe.prompt_cleared
        );
        let began = Instant::now();
        while !rec.status().is_active() {
            assert!(began.elapsed() < Duration::from_secs(5));
            host.tick(Monotonic::ZERO);
            std::thread::sleep(Duration::from_millis(10));
        }
        // No indicator frame was acknowledged: even configuration must wait.
        assert_eq!(configured.load(Ordering::SeqCst), 0);
        host.on_event(SurfaceEvent::Menu(MenuAction::Quit), Monotonic::ZERO);
        let began = Instant::now();
        while !host.should_exit() {
            assert!(began.elapsed() < Duration::from_secs(5));
            host.tick(Monotonic::ZERO);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(configured.load(Ordering::SeqCst), 0);
        assert!(rec.shutdown_status().drained());
        assert!(!rec.shutdown_status().save_failed);
        let audit = std::fs::read_to_string(root.path().join("audit.jsonl"))?;
        assert!(audit.contains(&format!("\"origin\":\"{name}\"")));
        if name == "detection-prompt" {
            assert!(audit.contains("\"detected_app\":\"us.zoom.xos\""));
        }
        std::fs::write(
            output.join(format!("{name}.txt")),
            format!(
                "{probe:#?}\nconfiguration_calls=0\ncapture_calls=0\nshutdown_drained=true\naudit_origin={name}\n"
            ),
        )?;
    }
    runtime.shutdown_timeout(Duration::from_secs(1));
    Ok(())
}
#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("owned native consent fixture requires macOS");
}
