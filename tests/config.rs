use murmur::config::resolve;
use std::collections::HashMap;
#[test]
fn finder_launch_finds_env_beside_app_even_with_unrelated_working_directory() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("Murmur.app/Contents/MacOS/murmur");
    let env = dir.path().join(".env");
    std::fs::write(&env, "DEEPGRAM_API_KEY=fixture\n").unwrap();
    assert_eq!(murmur::config::bundle_env(&exe), Some(env));
    assert_eq!(
        murmur::config::bundle_env(&dir.path().join("target/debug/murmur")),
        None
    );
}
#[test]
fn process_key_wins_over_file_and_keychain_without_logging_secrets() {
    let mut vars = HashMap::new();
    vars.insert("DEEPGRAM_API_KEY".into(), "process-secret".into());
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(".env");
    std::fs::write(&file, "DEEPGRAM_API_KEY=dotenv-fixture\n").unwrap();
    let key = resolve(&vars, Some(&file), || panic!("keychain must not be read")).unwrap();
    assert_eq!(key.source, "environment");
    assert_eq!(key.key.expose(), "process-secret");
    assert!(!format!("{key:?}").contains("process-secret"));
}
#[test]
fn dotenv_is_parsed_as_data_and_blank_key_uses_keychain() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(".env");
    std::fs::write(&file, "DEEPGRAM_API_KEY='literal-$(not-executed)'\n").unwrap();
    let key = resolve(&HashMap::new(), Some(&file), || panic!()).unwrap();
    assert_eq!(key.key.expose(), "literal-$(not-executed)");
    assert_eq!(key.source, "dotenv");
    std::fs::write(&file, "DEEPGRAM_API_KEY=\n").unwrap();
    let key = resolve(&HashMap::new(), Some(&file), || {
        Ok(Some("keychain-secret".into()))
    })
    .unwrap();
    assert_eq!(key.key.expose(), "keychain-secret");
    assert_eq!(key.source, "FlyOnTheWall Keychain");
    assert!(!format!("{key:?}").contains("keychain-secret"));
}
#[test]
fn malformed_or_missing_explicit_env_fails_without_exposing_contents() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(".env");
    for vars in [
        HashMap::new(),
        HashMap::from([("DEEPGRAM_API_KEY".into(), "process-fixture".into())]),
    ] {
        let err = resolve(&vars, Some(&file), || panic!("keychain must not be read")).unwrap_err();
        assert_eq!(err, "Cannot read the configured .env file");

        std::fs::write(
            &file,
            "DEEPGRAM_API_KEY=dotenv-fixture\nBROKEN='secret-no-closing-quote",
        )
        .unwrap();
        let err = resolve(&vars, Some(&file), || panic!("keychain must not be read")).unwrap_err();
        assert_eq!(err, "Invalid .env syntax; values withheld");
        std::fs::remove_file(&file).unwrap();
    }
}

#[test]
fn keychain_errors_withhold_backend_details() {
    let err = resolve(&HashMap::new(), None, || {
        Err("unexpected keychain-secret".into())
    })
    .unwrap_err();
    assert_eq!(
        err,
        "Keychain read failed. Unlock it and allow this app if prompted."
    );
}

#[test]
fn doctor_reports_dotenv_source_and_withholds_the_key() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("credentials.env");
    std::fs::write(&file, "DEEPGRAM_API_KEY=\"doctor-fixture\"\n").unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_murmur"))
        .arg("doctor")
        .current_dir(dir.path())
        .env_clear()
        .env("HOME", dir.path())
        .env("FOTW_ENV_FILE", &file)
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success());
    assert!(stdout.contains("Deepgram credential available via dotenv"));
    assert!(!stdout.contains("doctor-fixture"));
    assert!(!stderr.contains("doctor-fixture"));
}

#[test]
fn doctor_rejects_a_missing_explicit_file_even_with_a_process_key() {
    let dir = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_murmur"))
        .arg("doctor")
        .current_dir(dir.path())
        .env_clear()
        .env("HOME", dir.path())
        .env("FOTW_ENV_FILE", "missing.env")
        .env("DEEPGRAM_API_KEY", "doctor-process-fixture")
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success());
    assert!(stderr.contains("Cannot read the configured .env file"));
    assert!(!stderr.contains("doctor-process-fixture"));
}
