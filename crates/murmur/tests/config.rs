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
    let key = resolve(&vars, None, || panic!("keychain must not be read")).unwrap();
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
    std::fs::write(&file, "DEEPGRAM_API_KEY=\n").unwrap();
    assert_eq!(
        resolve(&HashMap::new(), Some(&file), || Ok(Some(
            "keychain-secret".into()
        )))
        .unwrap()
        .key
        .expose(),
        "keychain-secret"
    );
}
#[test]
fn malformed_or_missing_explicit_env_fails_without_exposing_contents() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(".env");
    assert!(resolve(&HashMap::new(), Some(&file), || Ok(None)).is_err());
    std::fs::write(&file, "DEEPGRAM_API_KEY='secret-no-closing-quote").unwrap();
    let err = resolve(&HashMap::new(), Some(&file), || Ok(None)).unwrap_err();
    assert!(!err.contains("secret-no-closing-quote"));
}

/// Inside the recorder's app the keychain is the only key source, so the two
/// can never transcribe with different keys (docs/specs/MURMUR_MERGE.md D9).
#[test]
fn embedded_lookup_ignores_the_environment_and_dotenv() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(".env");
    std::fs::write(&file, "DEEPGRAM_API_KEY=from-dotenv\n").unwrap();
    let vars = HashMap::from([("DEEPGRAM_API_KEY".to_string(), "from-env".to_string())]);

    let embedded = murmur::config::resolve_for(true, &vars, Some(&file), || {
        Ok(Some("from-keychain".into()))
    })
    .unwrap();
    assert_eq!(embedded.key.expose(), "from-keychain");
    assert_eq!(embedded.source, "Murmur Keychain");
    let missing = murmur::config::resolve_for(true, &vars, Some(&file), || Ok(None)).unwrap_err();
    assert!(missing.starts_with("No Deepgram key."));
    assert!(!missing.contains("from-env"));

    // The CLI and the standalone app keep every fallback.
    let standalone =
        murmur::config::resolve_for(false, &vars, Some(&file), || panic!("not reached")).unwrap();
    assert_eq!(standalone.key.expose(), "from-env");
}

fn os(path: &std::path::Path) -> Option<std::ffi::OsString> {
    Some(path.as_os_str().to_owned())
}

#[test]
fn linux_settings_follow_xdg_and_macos_settings_do_not_move() {
    use murmur::config::settings_dir_for;
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let xdg = home.join("elsewhere");
    assert_eq!(
        settings_dir_for(true, os(home), None).unwrap(),
        home.join(".config/murmur")
    );
    assert_eq!(
        settings_dir_for(true, os(home), os(&xdg)).unwrap(),
        xdg.join("murmur")
    );
    // The specification says to ignore a relative or empty value.
    for ignored in ["", "relative/config"] {
        assert_eq!(
            settings_dir_for(true, os(home), Some(ignored.into())).unwrap(),
            home.join(".config/murmur")
        );
    }
    assert_eq!(
        settings_dir_for(false, os(home), os(&xdg)).unwrap(),
        home.join("Library/Application Support/Murmur")
    );
    assert!(settings_dir_for(true, None, None).is_err());
    // XDG alone is enough.
    assert_eq!(
        settings_dir_for(true, None, os(&xdg)).unwrap(),
        xdg.join("murmur")
    );
}

#[test]
fn settings_from_an_earlier_linux_build_stay_where_they_are_until_moved() {
    use murmur::config::settings_dir_for;
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let earlier = home.join("Library/Application Support/Murmur");
    std::fs::create_dir_all(&earlier).unwrap();
    std::fs::write(earlier.join("speech.json"), "{}").unwrap();
    assert_eq!(settings_dir_for(true, os(home), None).unwrap(), earlier);
    // A key file in the new folder must not hide the settings.
    let dir = home.join(".config/murmur");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("murmur.env"), "").unwrap();
    assert_eq!(settings_dir_for(true, os(home), None).unwrap(), earlier);
    std::fs::write(dir.join("speech.json"), "{}").unwrap();
    assert_eq!(
        settings_dir_for(true, os(home), None).unwrap(),
        home.join(".config/murmur")
    );
}

#[cfg(unix)]
#[test]
fn a_key_file_others_can_read_is_refused_by_name_and_not_by_content() {
    use murmur::config::private_env;
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(private_env(dir.path()).unwrap(), None);
    let file = dir.path().join("murmur.env");
    std::fs::write(&file, "DEEPGRAM_API_KEY=synthetic-secret\n").unwrap();
    for (mode, private) in [
        (0o600, true),
        (0o400, true),
        (0o640, false),
        (0o604, false),
        (0o644, false),
    ] {
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        let found = private_env(dir.path());
        if private {
            assert_eq!(found.unwrap().as_ref(), Some(&file), "{mode:o}");
        } else {
            let error = found.expect_err("readable by others");
            assert!(error.contains("chmod 600"), "{error}");
            assert!(!error.contains("synthetic-secret"));
        }
    }
    // Not something that can only look like a key file.
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    assert!(private_env(dir.path()).is_err());
}
