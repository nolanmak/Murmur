#![cfg(target_os = "macos")]

#[test]
fn run_points_to_the_app_without_starting_dictation() {
    for args in [&[][..], &["run"][..]] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_murmur"))
            .args(args)
            .env_clear()
            .output()
            .unwrap();

        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim_end(),
            "Dictation runs inside the app. Open it instead."
        );
        assert!(output.stderr.is_empty());
    }
}
