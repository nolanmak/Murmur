use murmur::vocabulary::ProfileFile as _;
fn main() {
    let command = std::env::args().nth(1).unwrap_or_else(|| "run".into());
    let desktop_help = if cfg!(target_os = "linux") {
        "run     Open the Murmur dictation window (Start, Stop, Cancel, Copy transcript)"
    } else {
        "run     Launch the macOS menu-bar app (use the .app bundle)"
    };
    let desktop_controls = if cfg!(target_os = "macos") {
        "\n\nHold Control to dictate; release to insert; Esc cancels.\nRun scripts/build-app.sh and launch the resulting .app for capture."
    } else {
        ""
    };
    let result = match command.as_str() {
        "--help" | "help" => {
            println!(
                "Murmur — desktop dictation\n\n{desktop_help}\ndoctor  Report provider configuration without printing secrets\nspeech  Select parakeet, whisper [URL], local [URL], streaming, deepgram or fallback [parakeet|whisper] [URL];\n        speech install-parakeet [--parakeet-from DIR] [--vad-from DIR] installs the Parakeet model;\n        speech install-streaming [--from DIR] installs the streaming (Nemotron 3.5) model\nlanguage CODE  Select an explicit transcription language (default en)\nvocabulary  Import/export/validate a versioned vocabulary profile\ncleanup  Configure a provider, then explicitly turn text cleanup on/off\nhistory  Manage optional local transcript history and retry a selected entry\nprivacy  Choose offline-all (local speech, no cleanup) or configured providers\n{}{desktop_controls}",
                murmur::agent::cli::USAGE
            );
            #[cfg(target_os = "linux")]
            println!(
                "x11-insert gui|terminal  Deliver a finalized transcript over the X11 JSON protocol"
            );
            Ok(())
        }
        "speech" => configure_speech(),
        "history" => manage_history(),
        "cleanup" => configure_cleanup(false),
        "privacy" => configure_cleanup(true),
        "vocabulary" => configure_vocabulary(),
        "language" => configure_language(),
        "doctor" => doctor(),
        "speak" | "mcp" | "agent" | "audiobook" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            murmur::agent::cli::main(&command, &args)
        }
        #[cfg(target_os = "macos")]
        "review-preview" => murmur::platform::macos::preview_remote_review(),
        #[cfg(target_os = "linux")]
        "x11-insert" => x11_insert(),
        "run" => {
            #[cfg(target_os = "macos")]
            {
                murmur::platform::macos::run()
            }
            #[cfg(target_os = "linux")]
            {
                murmur::platform::linux::run()
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            {
                Err("Desktop dictation requires macOS or Linux".to_string())
            }
        }
        _ => Err("Unknown command; use --help".to_string()),
    };
    if let Err(error) = result {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

fn manage_history() -> Result<(), String> {
    use murmur::dictation_history::{FileHistory, UNAVAILABLE, now};
    use std::io::{self, IsTerminal, Write};

    const USAGE: &str =
        "Usage: murmur history on --allow-plaintext | off | list | retry ID | delete ID | clear";
    const MISSING: &str = "Transcript unavailable. Run murmur history list to select an entry.";
    let args: Vec<_> = std::env::args().skip(2).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let history = FileHistory::for_app()?;
    let now = now();
    let unavailable = |_: io::Error| UNAVAILABLE.to_string();
    match args.as_slice() {
        ["on", "--allow-plaintext"] => {
            history.enable().map_err(unavailable)?;
            println!("Local plaintext transcript history enabled.");
        }
        ["off"] => {
            history.disable().map_err(unavailable)?;
            println!("Local transcript history disabled and cleared.");
        }
        ["clear"] => {
            history.clear(now).map_err(unavailable)?;
            println!("Local transcript history cleared.");
        }
        ["delete", id] => {
            if !history.delete(now, id).map_err(unavailable)? {
                return Err(MISSING.into());
            }
            println!("Transcript deleted.");
        }
        ["list"] => {
            let Some(history) = history.read(now).map_err(unavailable)? else {
                println!("Local transcript history is off.");
                return Ok(());
            };
            if history.entries().is_empty() {
                println!("Local transcript history is empty.");
            }
            for entry in history.entries().iter().rev() {
                println!("{}", entry.id());
            }
        }
        ["retry", id] => {
            let snapshot = history.read(now).map_err(unavailable)?;
            let text = snapshot
                .as_ref()
                .and_then(|history| history.select(id))
                .ok_or(MISSING)?;
            let stdout = io::stdout();
            let mut output = stdout.lock();
            if stdout.is_terminal() {
                for ch in text.chars() {
                    if ch.is_control() && !matches!(ch, '\n' | '\t') {
                        write!(output, "{}", ch.escape_default())
                            .map_err(|_| "Cannot display transcript")?;
                    } else {
                        write!(output, "{ch}").map_err(|_| "Cannot display transcript")?;
                    }
                }
                writeln!(output).map_err(|_| "Cannot display transcript")?;
            } else {
                output
                    .write_all(text.as_bytes())
                    .map_err(|_| "Cannot write transcript")?;
            }
            output.flush().map_err(|_| "Cannot write transcript")?;
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

fn configure_cleanup(privacy: bool) -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(2).collect();
    if !privacy
        && args
            .first()
            .is_some_and(|s| matches!(s.as_str(), "offline-all" | "configured"))
    {
        return Err("Use murmur privacy offline-all | configured".into());
    }
    if privacy && (args.len() != 1 || !matches!(args[0].as_str(), "offline-all" | "configured")) {
        return Err("Usage: murmur privacy offline-all | configured".into());
    }
    println!(
        "{}",
        murmur::cleanup_config::command(
            &args,
            &murmur::cleanup_config::Settings::path()?,
            &murmur::cleanup_config::NetworkPolicy::path()?
        )?
    );
    Ok(())
}

const SPEECH_USAGE: &str = "Usage: murmur speech parakeet | whisper [http://127.0.0.1:17863] | local [URL] | deepgram | fallback [parakeet|whisper] [URL] | install-parakeet [--parakeet-from DIR] [--vad-from DIR] | streaming | install-streaming [--from DIR]";

fn configure_speech() -> Result<(), String> {
    use murmur::speech::{LocalEngine, Provider};
    let args: Vec<String> = std::env::args().skip(2).collect();
    if args.first().map(String::as_str) == Some("install-streaming") {
        return install_streaming(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("install-parakeet") {
        return install_parakeet(&args[1..]);
    }
    let path = murmur::speech::Settings::path()?;
    let mut settings = murmur::speech::Settings::load(&path)?;
    // A URL is the Whisper gateway's, so giving one means Whisper.
    let mut engine = settings.local_engine;
    let mut url = None;
    for arg in args.iter().skip(1).map(String::as_str) {
        match arg {
            "parakeet" => engine = LocalEngine::Parakeet,
            "whisper" => engine = LocalEngine::Whisper,
            url_arg if url.is_none() && url_arg.starts_with("http") => {
                url = Some(url_arg);
                engine = LocalEngine::Whisper;
            }
            _ => return Err(SPEECH_USAGE.into()),
        }
    }
    let provider = match args.first().map(String::as_str) {
        Some("parakeet") if args.len() == 1 => Provider::LocalParakeet,
        Some("whisper") => Provider::LocalWhisper,
        Some("streaming") if args.len() == 1 => Provider::LocalStreaming,
        Some("local") => Provider::local(engine),
        Some("deepgram") if args.len() == 1 => Provider::Deepgram,
        Some("fallback") => Provider::backup(engine),
        _ => return Err(SPEECH_USAGE.into()),
    };
    if let Some(url) = url {
        if provider.local_engine() != Some(LocalEngine::Whisper) {
            return Err(SPEECH_USAGE.into());
        }
        settings.local_endpoint = url.into();
    }
    settings.select(provider);
    settings.save(&path)?;
    println!(
        "Saved {}; restart the running app to reload CLI changes.",
        murmur::engine_command::label(&settings.provider)
    );
    Ok(())
}

/// Explicit setup: the only CLI path that downloads a model.
fn install_parakeet(args: &[String]) -> Result<(), String> {
    let mut sources = murmur::local_parakeet::InstallSources::default();
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        let dir = iter.next().ok_or(SPEECH_USAGE)?;
        match flag.as_str() {
            "--parakeet-from" => sources.parakeet = Some(dir.into()),
            "--vad-from" => sources.vad = Some(dir.into()),
            _ => return Err(SPEECH_USAGE.into()),
        }
    }
    let service = murmur::local_parakeet::Endpoint::shared().service().clone();
    let progress: murmur::local_parakeet::Progress =
        std::sync::Arc::new(|line| eprintln!("{line}"));
    murmur::capture::block_on_detached(async move { service.install(sources, progress).await })??;
    println!(
        "Installed Parakeet Unified and Silero VAD in {}. Licenses: {}",
        murmur::local_parakeet::models_root()?.display(),
        murmur::local_parakeet::ATTRIBUTION
    );
    Ok(())
}
fn configure_language() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        return Err("Usage: murmur language CODE (for example en, es, fr-CA)".into());
    }
    let path = murmur::vocabulary::Profile::path()?;
    murmur::language::save_choice(&path, &args[2])?;
    println!(
        "Saved language for the next utterance. Provider/model support is checked before capture."
    );
    Ok(())
}

fn configure_vocabulary() -> Result<(), String> {
    use murmur::vocabulary::{Profile, Snippet};
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        return Err("Usage: murmur vocabulary import|export|validate|example FILE".into());
    }
    let file = std::path::Path::new(&args[3]);
    match args[2].as_str() {
        "import" => Profile::read(file)?.save(&Profile::path()?)?,
        "export" => Profile::load(&Profile::path()?)?.save(file)?,
        "validate" => {
            Profile::read(file)?;
        }
        "example" => Profile {
            version: 1,
            language: "en".into(),
            recognition_hints: vec!["Project Acorn".into()],
            snippets: vec![Snippet {
                name: "sign off".into(),
                text: "Thanks,\nExample team".into(),
            }],
            corrections: vec![murmur::vocabulary::Correction {
                word: "open telemetry".into(),
                replacement: Some("OpenTelemetry".into()),
                matching_threshold: None,
            }],
        }
        .save(file)?,
        _ => return Err("Usage: murmur vocabulary import|export|validate|example FILE".into()),
    }
    println!(
        "Vocabulary profile processed. Changes apply to the next utterance; local Whisper text is corrected from recognition hints and corrections."
    );
    Ok(())
}

fn doctor() -> Result<(), String> {
    let vocabulary = murmur::vocabulary::Profile::load(&murmur::vocabulary::Profile::path()?)?;
    println!(
        "Vocabulary: {} recognition hints, {} corrections, {} snippets (contents withheld). Deepgram receives hints as keyterms; local engines' text gets {} vocabulary corrections instead. Snippets work with every provider.",
        vocabulary.recognition_hints.len(),
        vocabulary.corrections.len(),
        vocabulary.snippets.len(),
        murmur::vocabulary::VocabularyMatcher::new(&vocabulary).len()
    );
    let settings = murmur::speech::Settings::load(&murmur::speech::Settings::path()?)?;
    println!(
        "Selected language: {} (checked against provider/model before capture).",
        vocabulary.language
    );
    let privacy = murmur::cleanup_config::NetworkPolicy::load(
        &murmur::cleanup_config::NetworkPolicy::path()?,
    )?;
    let local = settings.effective_local_engine();
    match local {
        murmur::speech::LocalEngine::Parakeet => println!(
            "Local engine: Local Parakeet (helper {}, models in {}). Install with `murmur speech install-parakeet`; nothing downloads during dictation.",
            fotw_speechd_client::locate_helper().map_or("not bundled in this build".into(), |p| p
                .display()
                .to_string()),
            murmur::local_parakeet::models_root()?.display()
        ),
        murmur::speech::LocalEngine::Whisper => println!(
            "Local engine: Local Whisper at {}.",
            settings.local_endpoint
        ),
    }
    if privacy.offline_all {
        println!("Offline-all: local speech only, cleanup disabled; cloud credentials not read.");
        if settings.provider == murmur::speech::Provider::LocalStreaming {
            println!(
                "Dictation uses Local streaming (Nemotron 3.5), falling back to {}.",
                local.label()
            );
        }
        return Ok(());
    }
    match settings.provider {
        murmur::speech::Provider::Deepgram => murmur::config::load().map(|c| {
            println!(
                "Deepgram credential available via {} (value hidden).",
                c.source
            )
        }),
        murmur::speech::Provider::DeepgramThenWhisper
        | murmur::speech::Provider::DeepgramThenParakeet => {
            println!(
                "Deepgram → {} fallback. Install the local engine before relying on offline recovery. No model downloads occur during capture.",
                local.label()
            );
            Ok(())
        }
        murmur::speech::Provider::LocalParakeet => {
            println!("Local Parakeet. No cloud credentials required.");
            Ok(())
        }
        murmur::speech::Provider::LocalWhisper => {
            println!(
                "Local Whisper at {}. No cloud credentials required. Use scripts/local-whisper.py --app murmur status for engine readiness.",
                settings.local_endpoint
            );
            Ok(())
        }
        murmur::speech::Provider::LocalStreaming => {
            println!(
                "Local streaming (Nemotron 3.5 through fotw-speechd), falling back to {}. No cloud credentials required. Install the model with `murmur speech install-streaming`.",
                local.label()
            );
            Ok(())
        }
    }
}

/// Explicit setup: the only path that downloads the streaming model.
fn install_streaming(args: &[String]) -> Result<(), String> {
    let from = match args {
        [] => None,
        [flag, dir] if flag == "--from" => Some(std::path::PathBuf::from(dir)),
        _ => return Err("Usage: murmur speech install-streaming [--from DIR]".into()),
    };
    let endpoint = murmur::local_streaming::Endpoint::shared();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Cannot start runtime".to_string())?;
    println!("Installing the streaming model (about 1.2 GB unless --from is given)…");
    runtime.block_on(endpoint.service().install(from))?;
    println!("Installed. {}", murmur::local_streaming::ATTRIBUTION);
    println!(
        "If Murmur is running with this model already loaded, restart it to use the new copy."
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn x11_insert() -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    let mut args = std::env::args_os().skip(2);
    let profile = args.next().ok_or("Usage: murmur x11-insert gui|terminal")?;
    if args.next().is_some() || (profile != "gui" && profile != "terminal") {
        return Err("Usage: murmur x11-insert gui|terminal".into());
    }
    let error = std::process::Command::new("python3")
        .args(["-I", "-c", include_str!("platform/x11_insertion.py")])
        .arg(profile)
        .exec();
    Err(format!("Could not start the X11 delivery adapter: {error}"))
}
