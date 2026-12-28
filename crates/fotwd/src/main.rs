//! `fotwd` — the Murmur daemon, and the command line for its library.
//!
//! `fotwd serve` is what the app bundle runs: the loopback web dashboard,
//! recordings started from it, transcription with Deepgram or on-device
//! whisper.cpp (`fotwd stt` picks), the SQLCipher library, and the background retention sweeper,
//! summary backfill and GitHub export worker. A bare launch with no arguments
//! and no terminal (a Finder double-click) does the same. Every other
//! subcommand works on that same library from a terminal: `key`, `stt` and
//! `engine` configure it, `recover` opens it with the Recovery Key, `export`,
//! `export-all`, `export-okf` and `import` move meetings out and in, `mcp`
//! serves it to a local agent, and `record` captures one meeting without the
//! dashboard. The usage text in `main`'s fallback arm lists them all.
//!
//! App-bundle serving launches and `fotwd shell` connect the native shell to the same daemon.
//! Loose CLI serving preserves its terminal doorway. App-bundle serving always
//! connects native controls; AppKit runs only on the native main thread.
//!
//! # Provider keys never touch disk or argv
//!
//! `fotwd key set <provider>` reads the key from stdin into the OS keychain.
//! An argument would put it in the process argument vector, where any
//! same-user process can read it, and in the shell history file; a config
//! file is what `fotw-secrets` and the keychain exist to prevent.
//! `DEEPGRAM_API_KEY` is still read as a fallback when the keychain yields no
//! Deepgram key, and `fotwd record` says so when it uses it, because an
//! environment variable is readable by every child process.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use fotw_audio::{AudioPlatform, DeviceId, FormatRequest, platform};
use fotw_secrets::{KeyStore, Provider, SecretKey};
use fotw_shell::StartOrigin;
use fotw_store::{ArchiveOptions, Db};
use fotw_summarize::template::{TemplateSet, default_templates_dir};
use fotwd::audit::{AuditKind, AuditLog};
use fotwd::consent::{JurisdictionSignals, Rules};
use fotwd::persist;
use fotwd::secrets;
use fotwd::session::{self, Transcription};

fn main() -> ExitCode {
    #[cfg(target_os = "macos")]
    if let Some(result) = fotwd::local_summary::run_worker_if_requested() {
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let terminal = std::io::IsTerminal::is_terminal(&std::io::stdin());
    if fotwd::native_launch::should_launch(
        fotwd::recording::DaemonRecorder::launched_as_app(),
        terminal,
        &args,
    ) {
        let root = if args.first().is_some_and(|a| a == "serve" || a == "shell") {
            positionals(&args[1..], &["--port"])
                .first()
                .map_or_else(default_root, PathBuf::from)
        } else {
            default_root()
        };
        let launch = if args.iter().any(|a| a == "--print-url") {
            fotwd::serve::Launch::PrintUrl
        } else if args.iter().any(|a| a == "--no-open") {
            fotwd::serve::Launch::Nothing
        } else {
            fotwd::serve::Launch::OpenBrowser
        };
        let port = match fotwd::serve::parse_port(&args) {
            Ok(port) => port,
            Err(error) => {
                eprintln!("fotwd: {error}");
                return ExitCode::FAILURE;
            }
        };
        return match fotwd::native_launch::run(root, launch, port) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("fotwd: {error}");
                ExitCode::FAILURE
            }
        };
    }
    match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(run_cli(args)),
        Err(error) => {
            eprintln!("fotwd: could not start the runtime: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run_cli(args: Vec<String>) -> ExitCode {
    match args.first().map(String::as_str) {
        #[cfg(all(target_os = "macos", feature = "test-guards"))]
        Some("--test-local-summary-parent") => {
            // Owned integration fixture only: never open a meeting library or
            // resolve a real summary provider. The fake native has its own
            // bounded lifetime even when this parent is deliberately killed.
            let result = async {
                let config = args.get(1).ok_or("fixture configuration missing")?;
                let ready = args.get(2).ok_or("fixture readiness path missing")?;
                let config: fotwd::local_summary::RuntimeConfig = serde_json::from_slice(
                    &std::fs::read(config).map_err(|_| "fixture read failed")?,
                )
                .map_err(|_| "fixture configuration invalid")?;
                let adapter = fotwd::local_summary::LocalAdapter::launch(config).await?;
                std::fs::write(ready, "ready").map_err(|_| "fixture readiness failed")?;
                if args.get(3).is_some_and(|value| value == "--crash-owner") {
                    use fotw_summarize::LlmAdapter;
                    let crash = PathBuf::from(args.get(4).ok_or("fixture crash gate missing")?);
                    let followup =
                        PathBuf::from(args.get(5).ok_or("fixture followup gate missing")?);
                    let until = tokio::time::Instant::now() + Duration::from_secs(15);
                    while !crash.exists() {
                        if tokio::time::Instant::now() >= until {
                            return Err("fixture crash gate timed out".into());
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    adapter.crash_owner_for_testing().await?;
                    // The driver observes native exit before permitting any
                    // subsequent call. A call cannot be its cleanup trigger.
                    while !followup.exists() {
                        if tokio::time::Instant::now() >= until {
                            return Err("fixture followup gate timed out".into());
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    let request = fotw_summarize::LlmRequest {
                        model: adapter.model_id().into(),
                        system: "synthetic".into(),
                        document: None,
                        user_notes: None,
                        instruction: "synthetic".into(),
                        citations: false,
                        output_format: None,
                        effort: None,
                        max_output_tokens: 128,
                    };
                    match adapter.complete(&request).await {
                        Err(fotw_summarize::SummarizeError::Transport(message))
                            if message.contains("local runtime stopped")
                                || message.contains("local runtime exited") => {}
                        _ => return Err("fixture call was not fenced after owner exit".into()),
                    }
                    return adapter.shutdown().await;
                }
                std::future::pending::<()>().await;
                adapter.shutdown().await
            }
            .await;
            match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("local summary fixture: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("shell") => {
            eprintln!("fotwd: the native shell requires macOS");
            ExitCode::FAILURE
        }
        Some("record") => {
            let acknowledged = args.iter().any(|a| a == "--i-have-consent");
            let positional: Vec<&String> =
                args[1..].iter().filter(|a| !a.starts_with("--")).collect();
            let secs: u64 = positional
                .first()
                .and_then(|s| s.parse().ok())
                .unwrap_or(10);
            let root = positional
                .get(1)
                .map_or_else(default_root, |s| PathBuf::from(s.as_str()));
            record(root, secs, acknowledged).await
        }
        Some("serve") => {
            // `positionals` so that the number after `--port` is not mistaken
            // for the sessions directory.
            let root = positionals(&args[1..], &["--port"])
                .first()
                .map_or_else(default_root, PathBuf::from);
            if let Err(e) = std::fs::create_dir_all(&root) {
                eprintln!("fotwd: cannot create {}: {e}", root.display());
                return ExitCode::FAILURE;
            }
            let launch = if args.iter().any(|a| a == "--print-url") {
                fotwd::serve::Launch::PrintUrl
            } else if args.iter().any(|a| a == "--no-open") {
                fotwd::serve::Launch::Nothing
            } else {
                fotwd::serve::Launch::OpenBrowser
            };
            let port = match fotwd::serve::parse_port(&args) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("fotwd: {e}");
                    return ExitCode::FAILURE;
                }
            };
            match fotwd::serve::serve(root, launch, port).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("fotwd: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("disclose") => {
            let root = args.get(1).map_or_else(default_root, PathBuf::from);
            let kit = fotwd::disclosure::kit_for_library(&root);
            println!("── paste into the meeting chat ──");
            println!("{}", kit.chat_notice());
            println!();
            println!("── paste into a calendar invite ──");
            println!("{}", kit.calendar_blurb());
            println!();
            println!("── say out loud ──");
            println!("{}", kit.verbal_script());
            ExitCode::SUCCESS
        }
        Some("disclosure-record") => disclosure_record(&args[1..]),
        Some("onboard") => onboard(),
        Some("detect") => {
            let secs = args
                .get(1)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(120);
            detect(secs)
        }
        Some("dedupe") => dedupe_command(&args[1..]),
        Some("engine") => engine_command(&args[1..]).await,
        Some("stt") => stt_command(&args[1..]).await,
        Some("key") => key_command(&args[1..]),
        Some("recover") => {
            let pos = positionals(&args[1..], &[]);
            let root = pos.first().map_or_else(default_root, PathBuf::from);
            recover_command(data_root_of(&root), args.iter().any(|a| a == "--check"))
        }
        Some("summarize") => {
            let positional: Vec<&String> =
                args[1..].iter().filter(|a| !a.starts_with("--")).collect();
            let Some(id) = positional.first().map(|s| (*s).clone()) else {
                eprintln!("usage: fotwd summarize <meeting-id> [dir] [--template <slug>]");
                eprintln!("Retries summary generation only.");
                return ExitCode::FAILURE;
            };
            let root = positional
                .get(1)
                .map_or_else(default_root, |s| PathBuf::from(s.as_str()));
            let slug = flag_value(&args, "--template");
            summarize_command(root, id, slug).await
        }
        Some("retitle-legacy") => {
            let pos = positionals(&args[1..], &[]);
            let root = pos.first().map_or_else(default_root, PathBuf::from);
            retitle_legacy_command(root, args.iter().any(|a| a == "--apply")).await
        }
        Some("list") => {
            let root = args.get(1).map_or_else(default_root, PathBuf::from);
            list(root)
        }
        Some("release-unlock-review") => {
            if args.len() > 2 || args.get(1).is_some_and(|arg| arg.starts_with('-')) {
                eprintln!("usage: fotwd release-unlock-review [dir]");
                return ExitCode::FAILURE;
            }
            let root = args.get(1).map_or_else(default_root, PathBuf::from);
            release_unlock_review(&root)
        }
        Some("retention") => {
            let pos = positionals(&args[1..], &["--days", "--budget-gib", "--meeting-days"]);
            let root = pos.first().map_or_else(default_root, PathBuf::from);
            retention_command(root, &args[1..])
        }
        Some("templates") => templates_command(&args[1..]),
        Some("export") => export_command(&args[1..]),
        Some("export-all") => export_all_command(&args[1..]),
        Some("export-okf") => export_okf_command(&args[1..]),
        Some("mcp") => mcp_command(&args[1..]),
        Some("import") => import_command(&args[1..]),
        Some("encrypt-recordings") => encrypt_recordings_command(&args[1..]),
        Some("decrypt-session") => decrypt_session_command(&args[1..]),
        // The double-click. Finder runs the bundle executable with no
        // arguments and no terminal; usage printed to a stdout nobody can
        // see reads as "the app doesn't open". See `serve::bare_launch`.
        None if fotwd::serve::bare_launch(std::io::IsTerminal::is_terminal(&std::io::stdin()))
            == fotwd::serve::BareLaunch::Serve =>
        {
            let root = default_root();
            if let Err(e) = std::fs::create_dir_all(&root) {
                eprintln!("fotwd: cannot create {}: {e}", root.display());
                return ExitCode::FAILURE;
            }
            match fotwd::serve::serve(
                root,
                fotwd::serve::Launch::OpenBrowser,
                fotwd::serve::DEFAULT_PORT,
            )
            .await
            {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("fotwd: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => {
            eprintln!(
                "usage: fotwd <serve [dir] [--port <n>] | shell [dir] [--port <n>] | record [seconds] [dir] [--i-have-consent] | \
                 list [dir] | summarize <id> [dir] [--template <slug>] | disclose [dir] | disclosure-record <id> <channel> <actor> <notice> [--at-ms <ms>] [--dir <dir>] | \
                 onboard | detect [seconds] | \
                 retention [dir] [--apply] [--days <n>] [--budget-gib <n>] [--meeting-days <n>] | \
                 key <set <provider>|list> | engine [off|local|download-local|anthropic|claude-cli|codex-cli] | \
                 stt [models|local|fallback [--model <name|path>] [--language <code>]|deepgram|test <wav>] | \
                 dedupe <id|--all> [dir] [--revert <transcript-id>] | \
                 recover [dir] [--check] | \
                 retitle-legacy [dir] [--apply] | \
                 templates <list|install|show <slug>> | \
                 export <id> [dir] [--format md|txt|json] [--out <file>] | \
                 release-unlock-review [dir] | \
                 export-all <dest> [dir] [--audio] [--resume] [--yes-plaintext] | \
                 export-okf <dest> [dir] | \
                 mcp [dir] | \
                 import <dest> [dir] | \
                 encrypt-recordings [dir] [--apply] | \
                 decrypt-session <session-id> <dest> [dir]>"
            );
            eprintln!();
            eprintln!("  Run `fotwd key set deepgram` to transcribe as well as record, or");
            eprintln!("  `fotwd stt local` to transcribe on this Mac with whisper.cpp.");
            eprintln!("  Without either the meeting is still recorded, but not transcribed,");
            eprintln!("  and no command transcribes the saved audio afterwards.");
            ExitCode::FAILURE
        }
    }
}

/// The value after a `--flag`, if it is present and has one.
fn flag_value(args: &[String], flag: &str) -> Option<String> {
    let at = args.iter().position(|a| a == flag)?;
    args.get(at + 1)
        .filter(|v| !v.starts_with("--"))
        .map(ToOwned::to_owned)
}

/// Positional arguments, `--flags` and their values removed.
fn positionals<'a>(args: &'a [String], value_flags: &[&str]) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
            continue;
        }
        if a.starts_with("--") {
            skip = value_flags.contains(&a.as_str());
            continue;
        }
        out.push(a.as_str());
    }
    out
}

/// The app data root: `<sessions>/..`, matching [`fotwd::open_library`].
fn data_root_of(sessions: &std::path::Path) -> PathBuf {
    sessions.parent().unwrap_or(sessions).to_path_buf()
}

/// `fotwd templates <list|install|show <slug>>`.
///
/// Templates are files (SUM-08), so this command exists to point at the
/// directory rather than to manage anything: everything it does can also be
/// done with `ls`, `$EDITOR` and `git`, which is the entire argument for files
/// over an in-app editor.
fn templates_command(args: &[String]) -> ExitCode {
    let dir = default_templates_dir();
    match args.first().map(String::as_str) {
        Some("install") => match TemplateSet::install_builtins(&dir) {
            Ok(written) => {
                println!("  templates  : {}", dir.display());
                if written.is_empty() {
                    println!("  (all six were already there — nothing was overwritten)");
                } else {
                    for p in &written {
                        println!(
                            "  + {}",
                            p.file_name().unwrap_or_default().to_string_lossy()
                        );
                    }
                }
                println!();
                println!("  These are yours now. Edit them, keep them in git, share them.");
                println!("  `install` never overwrites a file you have edited; delete one to");
                println!("  get ours back.");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("fotwd: cannot write {}: {e}", dir.display());
                ExitCode::FAILURE
            }
        },
        Some("show") => {
            let Some(slug) = args.get(1) else {
                eprintln!("usage: fotwd templates show <slug>");
                return ExitCode::FAILURE;
            };
            match TemplateSet::load_or_builtin(&dir) {
                Ok(set) => match set.get(slug) {
                    Some(t) => {
                        println!("{}", t.prompt_body());
                        ExitCode::SUCCESS
                    }
                    None => {
                        eprintln!("fotwd: no template `{slug}`");
                        ExitCode::FAILURE
                    }
                },
                Err(e) => {
                    eprintln!("fotwd: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        None | Some("list") => match TemplateSet::load_or_builtin(&dir) {
            Ok(set) => {
                println!("  templates  : {}", dir.display());
                if !dir.exists() {
                    println!("  (not installed yet — showing the built-in defaults)");
                }
                println!();
                for t in set.iter() {
                    println!("  {:<16} {}", t.slug, t.description);
                    if !t.default_for.is_empty() {
                        println!("  {:<16} default for: {}", "", t.default_for.join(", "));
                    }
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                // Located, and never a silent fallback: the whole point.
                eprintln!("fotwd: {e}");
                ExitCode::FAILURE
            }
        },
        Some(other) => {
            eprintln!("fotwd: unknown templates command `{other}`");
            eprintln!("usage: fotwd templates <list|install|show <slug>>");
            ExitCode::FAILURE
        }
    }
}

/// `fotwd export <meeting-id> [dir] [--format md|txt|json] [--out <file>]`.
/// `fotwd mcp [dir]` — serve the meeting library over MCP on stdio (MTG-11).
///
/// The agent (Claude Desktop, Cursor, Hermes, OpenClaw) spawns this and speaks
/// newline-delimited JSON-RPC down the pipe. Only JSON-RPC may reach stdout;
/// the library-open banner and any error go to stderr so they cannot corrupt
/// the stream.
fn mcp_command(args: &[String]) -> ExitCode {
    let parsed = fotwd::mcp::parse_args(args);
    let root = parsed
        .dir
        .as_deref()
        .map_or_else(default_root, PathBuf::from);
    let db = match open_db(&root) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("fotwd: {e}");
            return ExitCode::FAILURE;
        }
    };
    eprintln!("fotwd mcp: serving the meeting library over stdio");
    match fotwd::mcp::Server::new(db)
        .with_client(parsed.client)
        .serve_stdio()
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("fotwd: mcp server: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `fotwd export-okf <dest> [dir]` — write the whole library as a local OKF
/// bundle: one markdown file per meeting plus `index.md` and `log.md`.
///
/// The point is an agent can index the folder directly — a Filesystem MCP
/// server (OpenClaw) or `qmd` (Hermes) over `<dest>` gives the agent context
/// of the user's meetings, no GitHub round trip. The files are PLAIN TEXT, so
/// this says so, once, the way every unencrypted export does.
fn export_okf_command(args: &[String]) -> ExitCode {
    let pos = positionals(args, &[]);
    let Some(dest) = pos.first().map(PathBuf::from) else {
        eprintln!("usage: fotwd export-okf <dest> [dir]");
        return ExitCode::FAILURE;
    };
    let root = pos.get(1).map_or_else(default_root, PathBuf::from);

    let mut db = match open_db(&root) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("fotwd: {e}");
            return ExitCode::FAILURE;
        }
    };

    match fotwd::okf::export_bundle(&mut db, &dest) {
        Ok(count) => {
            println!(
                "  wrote {count} meetings + index.md + log.md to {}",
                dest.display()
            );
            println!("  PLAIN TEXT — not encrypted. Point a Filesystem MCP server or qmd at it.");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("fotwd: could not write the OKF bundle: {e}");
            ExitCode::FAILURE
        }
    }
}

fn export_command(args: &[String]) -> ExitCode {
    let pos = positionals(args, &["--format", "--out"]);
    let Some(id) = pos.first() else {
        eprintln!("usage: fotwd export <meeting-id> [dir] [--format md|txt|json] [--out <file>]");
        return ExitCode::FAILURE;
    };
    let root = pos.get(1).map_or_else(default_root, PathBuf::from);
    let format = flag_value(args, "--format").unwrap_or_else(|| "md".to_owned());

    let db = match open_db(&root) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("fotwd: {e}");
            return ExitCode::FAILURE;
        }
    };
    let doc = match db.export_meeting(id) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("fotwd: {e}");
            return ExitCode::FAILURE;
        }
    };

    let rendered = match format.as_str() {
        "md" | "markdown" => doc.to_markdown(),
        "txt" | "text" => doc.to_plain_text(),
        "json" => doc.to_json_pretty(),
        other => {
            eprintln!("fotwd: unknown format `{other}` (md, txt or json)");
            return ExitCode::FAILURE;
        }
    };

    match flag_value(args, "--out") {
        Some(path) => {
            if let Err(e) = std::fs::write(&path, &rendered) {
                eprintln!("fotwd: cannot write {path}: {e}");
                return ExitCode::FAILURE;
            }
            // Said every time a file is written, not only for bulk archives:
            // one meeting in the clear is still a meeting in the clear.
            println!(
                "  wrote {} ({} bytes, PLAIN TEXT — not encrypted)",
                path,
                rendered.len()
            );
        }
        None => print!("{rendered}"),
    }
    ExitCode::SUCCESS
}

/// `fotwd export-all <dest> [dir] [--audio] [--resume] [--yes-plaintext]`.
///
/// The acknowledgement is not a formality. The library database is
/// SQLCipher-encrypted and this writes every meeting the user has ever recorded
/// into an ordinary directory in plain text; somebody who has not registered
/// that has just undone the encryption without meaning to. With `--audio` the
/// audio files are decrypted, so any player opens them.
fn export_all_command(args: &[String]) -> ExitCode {
    let pos = positionals(args, &[]);
    let Some(dest) = pos.first().map(PathBuf::from) else {
        eprintln!("usage: fotwd export-all <dest> [dir] [--audio] [--resume] [--yes-plaintext]");
        return ExitCode::FAILURE;
    };
    let root = pos.get(1).map_or_else(default_root, PathBuf::from);
    let data_root = data_root_of(&root);
    let include_audio = args.iter().any(|a| a == "--audio");

    let db = match open_db(&root) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("fotwd: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Projected size first, before anything is written (issue #37).
    let projection = match db.projected_archive_size(&data_root) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("fotwd: {e}");
            return ExitCode::FAILURE;
        }
    };
    println!("  meetings   : {}", projection.meetings);
    if include_audio {
        println!(
            "  audio      : {} files, about {:.1} GB",
            projection.audio_files,
            projection.audio_bytes as f64 / 1_073_741_824.0
        );
    } else {
        println!(
            "  audio      : not included ({} files, about {:.1} GB — pass --audio to add it)",
            projection.audio_files,
            projection.audio_bytes as f64 / 1_073_741_824.0
        );
    }
    println!("  destination: {}", dest.display());
    println!();
    println!("  ⚠  THIS ARCHIVE WILL NOT BE ENCRYPTED.");
    println!("     Your library database is stored encrypted. This archive is not:");
    println!("     every transcript, note and summary will be readable by anyone who");
    println!("     can read these files. Deleting a meeting in Murmur will not");
    println!("     reach into it.");
    if include_audio {
        println!("     Audio is written decrypted: anyone with these files can play it.");
        println!("     .age recordings require the original library key.");
    }
    println!();

    if !args.iter().any(|a| a == "--yes-plaintext") {
        println!("  Re-run with --yes-plaintext to confirm you want this.");
        return ExitCode::FAILURE;
    }

    let opts = ArchiveOptions {
        include_audio,
        data_root: Some(data_root),
        templates_dir: Some(default_templates_dir()),
        resume: args.iter().any(|a| a == "--resume"),
    };

    let mut last = 0usize;
    match db.export_library(&dest, &opts, &mut |p| {
        if p.done != last {
            last = p.done;
            println!("  [{}/{}] {}", p.done, p.total, p.meeting_id);
        }
    }) {
        Ok(report) => {
            println!();
            println!(
                "  written    : {} ({} skipped)",
                report.written, report.skipped
            );
            if report.audio_files > 0 {
                println!(
                    "  audio      : {} files, {} bytes",
                    report.audio_files, report.audio_bytes
                );
            }
            for missing in &report.missing_media {
                println!("  ! recorded but not on disk: {missing}");
            }
            println!("  ✓ {}", dest.display());
            println!("    Read README.txt in there before you copy it anywhere.");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("fotwd: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `fotwd encrypt-recordings [dir] [--apply]`.
///
/// Holds the library's ownership lock throughout, so Murmur has to be quit:
/// nothing may record, sweep or delete while originals are being replaced.
fn encrypt_recordings_command(args: &[String]) -> ExitCode {
    let root = positionals(args, &[])
        .first()
        .map_or_else(default_root, PathBuf::from);
    let apply = args.iter().any(|a| a == "--apply");
    let data_root = data_root_of(&root);
    let fail = |message: &str| {
        eprintln!("fotwd: {message}");
        ExitCode::FAILURE
    };

    let _owner = match fotwd::instance::InstanceOwner::acquire(&root) {
        Ok(owner) => owner,
        Err(fotwd::instance::InstanceError::Busy) => {
            return fail("Murmur is running. Quit it, then run this again.");
        }
        Err(e) => return fail(&e.to_string()),
    };
    let mut db = match open_db(&root) {
        Ok(d) => d,
        Err(e) => return fail(&e),
    };
    // Plaintext audio outlives a lost key; encrypted audio does not.
    if apply && !fotw_secrets::recovery::blob_path_for(&data_root.join("db.sqlite3")).exists() {
        return fail(
            "this library has no Recovery Key, so losing the keychain entry would lose the \
             recordings too. Set one up first; nothing was changed.",
        );
    }

    let report = match fotwd::encrypt_recordings::run(&mut db, &data_root, apply, &mut |rel| {
        println!("  {rel}");
    }) {
        Ok(report) => report,
        Err(e) => return fail(&e),
    };
    println!(
        "  unencrypted : {} recordings, {:.1} MB",
        report.found,
        report.found_bytes as f64 / 1_048_576.0
    );
    if apply {
        println!("  encrypted   : {}", report.encrypted);
    }
    for (path, reason) in &report.problems {
        println!("  ! left as it was: {path}: {reason}");
    }
    if !apply && report.found > 0 {
        println!("  Nothing was changed. Re-run with --apply to encrypt them.");
        println!("  Each one is checked against its encrypted copy before the original is");
        println!("  removed. Copies in backups and files in sessions/ stay unencrypted.");
    }
    if report.problems.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// `fotwd decrypt-session <session-id> <dest> [dir]`.
///
/// A recording that was cut off is never archived, so its encrypted folder in
/// `sessions/` holds the only copy of its audio. This writes the files out,
/// readable by anyone who can read `dest`, and leaves the folder as it is.
fn decrypt_session_command(args: &[String]) -> ExitCode {
    let pos = positionals(args, &[]);
    let (Some(session), Some(dest)) = (pos.first(), pos.get(1).map(PathBuf::from)) else {
        eprintln!("usage: fotwd decrypt-session <session-id> <dest> [dir]");
        return ExitCode::FAILURE;
    };
    let root = pos.get(2).map_or_else(default_root, PathBuf::from);
    if std::path::Path::new(session).components().count() != 1 || session.starts_with('.') {
        eprintln!("fotwd: a session id is the name of a folder in sessions/");
        return ExitCode::FAILURE;
    }
    let dir = fotwd::retention::sessions_dir(&data_root_of(&root)).join(session);
    let written = open_db(&root).and_then(|db| {
        fotw_pipeline::seal::copy_plain(db.media_key(), &dir, &dest).map_err(|e| e.to_string())
    });
    match written {
        Ok(()) => {
            println!("  decrypted  : {}", dest.display());
            println!("  These files are not encrypted. Delete them when you are done.");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("fotwd: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `fotwd import <archive> [dir]`.
fn import_command(args: &[String]) -> ExitCode {
    let pos = positionals(args, &[]);
    let Some(src) = pos.first().map(PathBuf::from) else {
        eprintln!("usage: fotwd import <archive> [dir]");
        return ExitCode::FAILURE;
    };
    let root = pos.get(1).map_or_else(default_root, PathBuf::from);
    let data_root = data_root_of(&root);

    let mut db = match open_db(&root) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("fotwd: {e}");
            return ExitCode::FAILURE;
        }
    };

    match db.import_library_with(&src, Some(&default_templates_dir()), Some(&data_root)) {
        Ok(report) => {
            println!("  meetings   : {}", report.meetings);
            println!("  inserted   : {} rows", report.rows_inserted);
            println!("  already in : {} rows", report.rows_already_present);
            if report.templates_restored > 0 {
                println!("  templates  : {} restored", report.templates_restored);
            }
            if report.media_restored > 0 {
                println!("  media      : {} files restored", report.media_restored);
            }
            // Never silent: a conflict is the one outcome where the archive
            // did not fully win, and the user is the only one who can decide.
            for c in &report.conflicts {
                println!("  ! {}/{}: {}", c.table, c.id, c.detail);
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("fotwd: {e}");
            eprintln!("  Nothing was imported — the library is unchanged.");
            ExitCode::FAILURE
        }
    }
}

/// A per-run session id, used to stamp every transcript segment.
fn session_id() -> String {
    format!(
        "fotwd-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    )
}

fn default_root() -> PathBuf {
    fotwd::default_session_root()
}

async fn record(root: PathBuf, seconds: u64, acknowledged: bool) -> ExitCode {
    if let Err(e) = std::fs::create_dir_all(&root) {
        eprintln!("fotwd: cannot create {}: {e}", root.display());
        return ExitCode::FAILURE;
    }

    // CON-05: the consent gate runs BEFORE anything is captured. Detection
    // arms; the user starts. Recording first and asking afterwards is the
    // conduct pleaded against Granola.
    let home = std::env::var("FOTW_JURISDICTION").unwrap_or_else(|_| "US-CA".to_owned());
    let escalation = Rules::builtin().escalate(&JurisdictionSignals::home(&home));
    println!("{}", escalation.user_text());
    if escalation.blocks() && !acknowledged {
        println!();
        println!("  Recording is blocked until you confirm every participant has");
        println!("  consented. Re-run with --i-have-consent, and use the disclosure");
        println!("  text from `fotwd disclose` to actually tell them.");
        println!();
        println!("  (set FOTW_JURISDICTION to your own jurisdiction; it defaults to");
        println!("   US-CA, the strictest common case, rather than guessing)");
        return ExitCode::FAILURE;
    }
    println!();

    let meeting_days =
        match open_db(&root).and_then(|db| fotwd::retention::configured_meeting_days(&db)) {
            Ok(days) => days,
            Err(error) => {
                eprintln!("fotwd: {error}");
                return ExitCode::FAILURE;
            }
        };
    let preflight = fotwd::disclosure::Preflight {
        acknowledged_at_ms: acknowledged.then(fotw_store::now_ms),
        meeting_days: Some(meeting_days),
    };
    println!("  local meeting lifetime: {meeting_days} days from capture start");

    // Resolve the frozen policy before audit or any speech/provider setup.
    let scope = match fotwd::capture_settings::configured(&root) {
        Ok(scope) => scope,
        Err(error) => {
            eprintln!("fotwd: {error}");
            return ExitCode::FAILURE;
        }
    };

    // CON-01's acceptance criterion is about the audit log, not the UI: no
    // audio buffer reaches disk without a user-initiated Start recorded here
    // first. Written *before* the tap opens, so a crash during capture leaves
    // the record of who asked and what they were warned about.
    let audit = AuditLog::at(&root);
    if let Err(e) = audit.record(AuditKind::SessionStart {
        origin: StartOrigin::Cli.label().to_owned(),
        detected_app: None,
        jurisdiction_warning: escalation.user_text(),
        acknowledged_all_party: escalation.blocks() && acknowledged,
    }) {
        // A recording we cannot account for is not one we should make.
        eprintln!(
            "fotwd: could not write the audit log at {}: {e}",
            audit.path().display()
        );
        return ExitCode::FAILURE;
    }

    // The engine `fotwd stt` stored, as the dashboard's Start reads it, and
    // failing closed the same way: an unreadable choice may have been "never
    // off this machine".
    let settings = match open_db(&root).and_then(|db| fotwd::stt::SttSettings::read(&db)) {
        Ok(settings) => Some(settings),
        Err(e) => {
            eprintln!("fotwd: {e}");
            None
        }
    };
    // Both legs by default (#60): a transcript missing the user's half of
    // every conversation fails at the product's one job. On Deepgram the
    // second stream doubles the bill, so it is declinable — and the line
    // below says which legs are live, so the bill is never a surprise.
    let mic_stt = session::mic_stt_enabled(std::env::var("FOTW_MIC_STT").ok().as_deref());
    let transcription = match settings {
        None => {
            println!("  transcribe : off (the saved engine choice could not be read)");
            Transcription::Disabled
        }
        Some(settings) if settings.engine == fotwd::stt::SttEngine::Local => {
            let data_root = data_root_of(&root);
            println!(
                "  transcribe : on this Mac, whisper.cpp ({})",
                settings.model_path(&data_root).display()
            );
            fotwd::stt::local_transcription(&settings, &data_root, &session_id(), true, mic_stt)
        }
        Some(settings) if settings.engine == fotwd::stt::SttEngine::Fallback => {
            println!("  transcribe : Deepgram nova-3 with a prepared local backup");
            fotwd::stt::fallback_transcription(
                settings,
                data_root_of(&root),
                Box::new(move || {
                    let store = secrets::keystore().ok();
                    let (secret, _) = store.as_ref()
                        .and_then(|s| secrets::deepgram_key(*s as &dyn KeyStore))
                        .ok_or_else(|| "Deepgram-to-local mode requires a Deepgram key; add one or explicitly choose local-only".to_owned())?;
                    Ok(session::DeepgramLegs::for_session(
                        secret.expose(),
                        &session_id(),
                        true,
                        mic_stt,
                    ))
                }),
            )
        }
        Some(_) => {
            let key_store = secrets::keystore().ok();
            let found = key_store
                .as_ref()
                .and_then(|s| secrets::deepgram_key(*s as &dyn KeyStore));
            match found {
                Some((secret, origin)) => {
                    match origin {
                        secrets::Origin::Environment => println!(
                            "  transcribe : Deepgram nova-3 (key from DEEPGRAM_API_KEY — \
                             readable by any child process; prefer `fotwd key set deepgram`)"
                        ),
                        _ => println!("  transcribe : Deepgram nova-3 (key from keychain)"),
                    }
                    Transcription::Deepgram(session::DeepgramLegs::for_session(
                        secret.expose(),
                        &session_id(),
                        true,
                        mic_stt,
                    ))
                }
                None => {
                    println!(
                        "  transcribe : off (`fotwd key set deepgram` or `fotwd stt local` to enable)"
                    );
                    Transcription::Disabled
                }
            }
        }
    };

    // Admission owns and prepares the backup before opening any capture tap.
    let transcription = match transcription.prepare(&session::SessionControl::new()).await {
        Ok(transcription) => transcription,
        Err(error) => {
            eprintln!("fotwd: {error}");
            return ExitCode::FAILURE;
        }
    };
    let plat = platform::host();
    let system = match plat.open_system(scope, FormatRequest::any()) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("fotwd: could not open the system tap: {e}");
            return ExitCode::FAILURE;
        }
    };
    // The mic is optional on purpose: a machine with no input device should
    // still record the far end rather than refuse to start.
    let mic = plat
        .open_mic(&DeviceId::new("default"), FormatRequest::any())
        .ok();

    match (mic.is_some(), mic_stt) {
        (true, true) => println!("  streams    : system + mic (FOTW_MIC_STT=off for one)"),
        (true, false) => println!("  streams    : system only (FOTW_MIC_STT=off)"),
        (false, _) => println!("  streams    : system only (no input device)"),
    }

    // EXPERIMENTAL, unqualified echo cancellation; absent unless explicitly
    // opted in with FOTW_EXPERIMENTAL_AEC in an experimental-aec build.
    #[cfg_attr(not(feature = "experimental-aec"), allow(unused_mut))]
    let mut control = session::SessionControl {
        preflight: Some(preflight),
        ..Default::default()
    };
    #[cfg(feature = "experimental-aec")]
    {
        let admission = fotwd::live_aec::experimental::admit(|key| std::env::var_os(key));
        if let Some(notice) = admission.notice {
            println!("  echo cancel: {notice}");
        }
        control.processing = admission.processing;
    }

    println!("  recording  : {seconds}s");
    println!("  sessions   : {}", root.display());
    println!();

    match session::run_with_control(
        &root,
        system,
        mic,
        transcription,
        Duration::from_secs(seconds),
        control,
    )
    .await
    {
        Ok(outcome) => {
            if let Err(e) = audit.record(AuditKind::SessionEnd {
                session: outcome.dir.display().to_string(),
                duration_ms: seconds * 1_000,
            }) {
                eprintln!("  ! could not write the audit log: {e}");
            }
            println!("  system     : {} samples", outcome.system_samples);
            println!("  mic        : {} samples", outcome.mic_samples);
            // Per leg, because a total cannot tell a working microphone from a
            // dead one beside a live system tap (#81). The mic line is omitted
            // rather than printed as zeros when there was no mic leg: "no
            // microphone" and "a microphone that heard nothing" are the two
            // states this line exists to separate.
            println!(
                "  buffers    : system {} ({} silent)",
                outcome.system_buffers.total, outcome.system_buffers.silent
            );
            if let Some(mic) = outcome.mic_buffers {
                println!(
                    "               mic    {} ({} silent)",
                    mic.total, mic.silent
                );
            }
            // The daemon path prints these (`recording.rs`); the CLI never
            // did, so a degraded leg — or a dropped ring, since #79 — reached
            // a human only when it happened to fail the whole recording too.
            for e in &outcome.stt_errors {
                eprintln!("  ! this meeting was degraded: {e}");
            }

            if !outcome.segments.is_empty() {
                if let Err(e) = session::append_segments(&outcome.dir, &outcome.segments) {
                    eprintln!("  ! could not append the transcript: {e}");
                }
                println!("  segments   : {}", outcome.segments.len());
                println!();
                println!("  ── transcript ─────────────────────────────");
                for line in textwrap(&outcome.transcript_text(), 68) {
                    println!("  {line}");
                }
                println!("  ───────────────────────────────────────────");
            }

            // Persist AFTER the WAL is finalized, never instead of it. The
            // database is an index over the session directory: if this fails
            // the meeting is still on disk and can be imported again.
            //
            // Then promote: §9.2 gives the session directory a *scratch*
            // lifetime and `media/<yyyy>/<mm>/<id>/` a durable one. Skipping
            // that step is what left every recording sitting in `sessions/`
            // forever with the retention engine unable to see any of it.
            let data_root = data_root_of(&root);
            let mut archived = None;
            let mut persisted_id = None;
            // The session's capture lease is held until the meeting is saved,
            // so a daemon's start-up recovery cannot index it first.
            let library = open_db(&root).map(|mut db| {
                let saved = persist::persist_capture_for_review(&mut db, &outcome, None);
                (db, saved)
            });
            outcome.capture_lease.release();
            match library {
                Err(e) => eprintln!("  ! could not open the library: {e}"),
                Ok((mut db, saved)) => match saved {
                    Err(e) => eprintln!("  ! could not add to the library: {e}"),
                    Ok(None) => {
                        eprintln!("  ! no audio or notes were captured");
                        return ExitCode::FAILURE;
                    }
                    Ok(Some(id)) => {
                        println!("  meeting    : {id}");
                        persisted_id = Some(id.clone());
                        match fotwd::retention::promote_session(
                            &mut db,
                            &data_root,
                            &outcome.dir,
                            &id,
                            outcome.started_at_ms,
                        ) {
                            Ok(p) => {
                                println!(
                                    "  archived   : {} ({:.1} MiB Opus)",
                                    p.rel_dir,
                                    p.bytes() as f64 / 1_048_576.0
                                );
                                archived = Some(p.rel_dir);
                            }
                            // Never fatal, and never silent. The session
                            // directory survives every promotion failure, so
                            // the meeting is intact and the next daemon start
                            // finishes the job.
                            Err(e) => {
                                eprintln!("  ! could not archive the audio: {e}");
                                eprintln!(
                                    "    The recording is still at {} and will be",
                                    outcome.dir.display()
                                );
                                eprintln!("    archived the next time the daemon starts.");
                            }
                        }
                    }
                },
            }

            if persisted_id.is_none() {
                eprintln!("    Recording files remain at {}", outcome.dir.display());
                return ExitCode::FAILURE;
            }

            // Enrichment (#67/#68): title, summary, action items — derived
            // work over a meeting already safe on disk, so problems print
            // and nothing here can fail the recording.
            if let Some(id) = &persisted_id {
                let report = fotwd::enrich::enrich_meeting(&root, id).await;
                if let Some(title) = &report.title {
                    println!("  title      : {title}");
                }
                if let Some(version) = report.summary_version {
                    println!("  summary    : v{version} (with action items)");
                }
                for problem in &report.problems {
                    eprintln!("  ! enrichment: {problem}");
                }
            }

            println!();
            match &archived {
                Some(rel) => println!("  ✓ {}", data_root.join(rel).display()),
                None => println!("  ✓ {}", outcome.dir.display()),
            }

            // Only when *no* leg was audible: one quiet leg is a fact about
            // the meeting, not a fault (#81), and it has already printed its
            // own degradation line above. Nothing at all from either device is
            // still the failure this guidance was written for.
            if !outcome.captured_audio() {
                println!();
                println!("  ! every buffer from every leg was digitally silent.");
                println!("    Either nothing was playing, or the system-audio");
                println!("    permission was denied — macOS reports a denial as");
                println!("    silence, not as an error. Grant it under System");
                println!("    Settings > Privacy & Security > Screen & System");
                println!("    Audio Recording, then:");
                println!("      tccutil reset AudioCapture com.flyonthewall.fotw");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("fotwd: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `fotwd onboard` — walk the grants, verifying each by using it (issue #31).
///
/// Nothing here asks the system for a permission state it cannot honestly
/// report. The system-audio grant has no query API at all, and a denial
/// arrives as silence, so the only truthful test is a round trip: start a tap,
/// play a tone through the default output from another process, count what
/// came back.
///
/// The step that surprises people is the last one. On a developer's machine
/// this usually *passes* — and it passes for reasons that will not hold for a
/// user, because an unbundled binary launched from a terminal inherits the
/// terminal's grant. That case is reported as loudly as a failure.
fn onboard() -> ExitCode {
    use fotwd::onboard::{Environment, HostProbe, PROBE_WINDOW, Report, Step, interpret};

    println!("Murmur onboarding");
    println!();
    #[cfg(target_os = "macos")]
    if platform::macos::likely_builtin_speaker_route() {
        println!("  Your default audio devices appear to be built in.");
    }
    println!("  Use headphones during calls to keep remote voices out of your microphone.");
    println!();
    println!("  What is about to happen:");
    println!("    1. a one-second recording of your microphone");
    println!("    2. a test tone, and a one-second recording of your system audio");
    println!();
    println!("  Neither is written to disk. macOS may show a permission prompt;");
    println!("  the system-audio one appears only when the tap starts, and there");
    println!("  is no API to ask for it in advance.");
    println!();

    let env = Environment::detect();
    println!(
        "  bundle     : {}",
        if env.in_app_bundle { "yes" } else { "no" }
    );
    println!("  signature  : {:?}", env.signature);
    println!(
        "  launched by: {}",
        env.terminal.as_deref().unwrap_or("not a terminal")
    );
    println!();

    // The mic leg is different, and issue #31 says to handle it up front: its
    // authorization status is a real, queryable API. We still round-trip it
    // afterwards, because a status of "authorized" and a device that delivers
    // nothing are different failures.
    let plat = platform::host();
    let mic_state = plat.permission(fotw_audio::Permission::Microphone);
    println!("  microphone authorization: {mic_state:?}");
    if mic_state.is_blocking() {
        println!("    → System Settings → Privacy & Security → Microphone");
    }
    println!(
        "  system audio authorization: {:?} (no API exists; probing instead)",
        plat.permission(fotw_audio::Permission::SystemAudio)
    );
    println!();

    let probe = HostProbe;
    let mut report = Report::default();

    println!("  recording the microphone for {PROBE_WINDOW:?}…");
    let mic = probe.microphone(PROBE_WINDOW);
    report.push(Step::Microphone, interpret(Step::Microphone, &mic, &env));

    println!("  playing a tone and recording system audio for {PROBE_WINDOW:?}…");
    let system = probe.system_audio(PROBE_WINDOW);
    report.push(
        Step::SystemAudio,
        interpret(Step::SystemAudio, &system, &env),
    );

    println!();
    print!("{}", report.render());

    if report.ready() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// `fotwd detect` — watch meeting detection decide, and record nothing.
///
/// This command **cannot** start a recording, by construction: it holds a
/// [`Detector`](fotwd::detect::Detector) and prints its output. Arming is all
/// detection is allowed to do (CON-01), and this is the surface that makes
/// that visible on a real machine — join a call and watch it arm; leave Zoom
/// idling in the background and watch it not.
fn detect(seconds: u64) -> ExitCode {
    use fotw_audio::activity::ActivityProbe;
    use fotw_shell::{Monotonic, ShellCore, ShellEffect, ShellInput};
    use fotwd::detect::{Detection, Detector, DetectorConfig, NoCalendar};

    let plat = platform::host();
    let mut detector = Detector::new(DetectorConfig::default());
    // The real shell state machine, so what is printed is what the menu bar
    // would show -- including the assertion that nothing here ever produces
    // a StartCapture.
    let mut shell = ShellCore::new();

    println!("Murmur detect — {seconds}s, recording nothing");
    println!("  conjunction: a known conferencing app AND that app holding the mic");
    println!();

    let started = std::time::Instant::now();
    let mut last = String::new();
    while started.elapsed() < Duration::from_secs(seconds) {
        let now = Monotonic::from_duration(started.elapsed());
        let snapshot = plat.snapshot();
        let reason;
        let arg = match &snapshot {
            Ok(s) => Ok(s),
            Err(e) => {
                reason = e.to_string();
                Err(reason.as_str())
            }
        };

        let effects = match detector.poll(now, arg, &NoCalendar) {
            Detection::Arm(meeting) => {
                println!(
                    "  [{:>4}s] ARMED — {}",
                    now.as_duration().as_secs(),
                    meeting.headline()
                );
                println!("          evidence: {}", meeting.evidence);
                for line in meeting.consent_notice.lines() {
                    println!("          {line}");
                }
                println!("          → the user must now press Start. Nothing is recording.");
                shell.handle(ShellInput::MeetingDetected { at: now, meeting })
            }
            Detection::Clear => {
                println!("  [{:>4}s] cleared", now.as_duration().as_secs());
                shell.handle(ShellInput::DetectionCleared)
            }
            Detection::Idle | Detection::Hold => Vec::new(),
        };

        // The invariant, asserted at runtime on a real machine and not only in
        // the test suite.
        assert!(
            !effects.contains(&ShellEffect::StartCapture),
            "CON-01 violated: detection commanded capture"
        );

        if let Ok(s) = &snapshot {
            let line = summarise(s);
            if line != last {
                println!("  [{:>4}s] {line}", now.as_duration().as_secs());
                last = line;
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }

    let stats = detector.stats();
    println!();
    println!(
        "  armed {} time(s), started {} — conversion {:.0}%",
        stats.armed,
        stats.started,
        stats.conversion() * 100.0
    );
    println!("  (local only: these counters are never sent anywhere)");
    ExitCode::SUCCESS
}

/// One line describing what the machine is doing, for `fotwd detect`.
fn summarise(snapshot: &fotw_audio::ActivitySnapshot) -> String {
    let holders: Vec<String> = snapshot
        .input_holders()
        .map(|c| {
            c.bundle_id
                .clone()
                .unwrap_or_else(|| format!("pid {}", c.pid))
        })
        .collect();
    let input = snapshot.default_input.as_ref().map_or_else(
        || "no input device".to_owned(),
        |d| {
            format!(
                "{} [{:?}] running={}",
                d.name, d.transport, d.running_somewhere
            )
        },
    );
    format!(
        "{} clients · input {input} · mic held by [{}]",
        snapshot.clients.len(),
        holders.join(", ")
    )
}

/// Minimal greedy wrap. Not worth a dependency.
fn textwrap(s: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut line = String::new();
    for word in s.split_whitespace() {
        if !line.is_empty() && line.len() + 1 + word.len() > width {
            out.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        out.push(line);
    }
    if out.is_empty() {
        out.push("(no speech detected)".into());
    }
    out
}

fn disclosure_record(args: &[String]) -> ExitCode {
    let args_pos = positionals(args, &["--at-ms", "--dir"]);
    let [id, channel, actor, notice] = args_pos.as_slice() else {
        eprintln!(
            "usage: fotwd disclosure-record <id> <channel> <actor> <notice> [--at-ms <ms>] [--dir <dir>]"
        );
        return ExitCode::FAILURE;
    };
    let at = if args.iter().any(|arg| arg == "--at-ms") {
        let Some(at) = flag_value(args, "--at-ms").and_then(|value| value.parse().ok()) else {
            eprintln!("fotwd: --at-ms takes a Unix timestamp in milliseconds");
            return ExitCode::FAILURE;
        };
        at
    } else {
        fotw_store::now_ms()
    };
    let root = flag_value(args, "--dir").map_or_else(default_root, PathBuf::from);
    match open_db(&root).and_then(|mut db| {
        db.record_disclosure(id, channel, notice, actor, at)
            .map_err(|error| error.to_string())
    }) {
        Ok(()) => {
            println!("Disclosure recorded.");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("fotwd: {error}");
            ExitCode::FAILURE
        }
    }
}

/// `fotwd retention [dir] [--apply] [--days <n>] [--budget-gib <n>]`.
///
/// **Dry run unless `--apply` is passed**, and that default is not a
/// convenience. Deleting a user's meeting audio is the one irreversible thing
/// this program does, so the answer to "what is about to happen" has to be
/// obtainable without it happening. The background sweeper carries out the
/// policy the user configured; this command is how they see what that policy
/// means before trusting it.
fn retention_command(root: PathBuf, args: &[String]) -> ExitCode {
    let mut db = match open_db(&root) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("fotwd: {e}");
            return ExitCode::FAILURE;
        }
    };

    retention_with_db(&mut db, &root, args)
}

fn retention_with_db(db: &mut Db, root: &std::path::Path, args: &[String]) -> ExitCode {
    use fotwd::retention::{self, SweepMode};

    if args.iter().any(|arg| arg == "--meeting-days") {
        if args
            .iter()
            .any(|arg| matches!(arg.as_str(), "--apply" | "--days" | "--budget-gib"))
        {
            eprintln!("fotwd: set --meeting-days separately from audio policy changes and --apply");
            return ExitCode::FAILURE;
        }
        let result = flag_value(args, "--meeting-days")
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| "--meeting-days takes a positive whole number of days".to_owned())
            .and_then(|days| retention::set_meeting_days(db, days).map(|()| days));
        return match result {
            Ok(days) => {
                println!("New meetings expire {days} days after capture starts.");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("fotwd: {error}");
                ExitCode::FAILURE
            }
        };
    }

    let data_root = data_root_of(root);
    let days = match flag_value(args, "--days")
        .map(|value| value.parse::<u32>())
        .transpose()
    {
        Ok(days) => days,
        Err(_) => {
            eprintln!("fotwd: --days takes a whole number of days");
            return ExitCode::FAILURE;
        }
    };
    let budget = match flag_value(args, "--budget-gib")
        .map(|value| value.parse::<f64>())
        .transpose()
    {
        Ok(None) => None,
        Ok(Some(gib)) if gib >= 0.0 => Some(gib * 1_073_741_824.0),
        _ => {
            eprintln!("fotwd: --budget-gib takes a non-negative number");
            return ExitCode::FAILURE;
        }
    };
    let replacement = days
        .zip(budget)
        .filter(|(_, bytes)| *bytes < u64::MAX as f64);
    let mut settings = match (retention::settings(db), replacement) {
        (Ok(settings), _) => settings,
        (Err(retention::SettingsError::Damaged), Some((default_days, budget_bytes))) => {
            let replacement = fotw_pipeline::retention::RetentionSettings {
                default_days,
                budget_bytes: budget_bytes as u64,
            };
            return match retention::set_settings(db, &replacement) {
                Ok(()) => {
                    println!(
                        "Saved replacement retention settings. Run retention again to preview or apply them."
                    );
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!(
                        "fotwd: could not save replacement retention settings: {error}. Retry when the library is available."
                    );
                    ExitCode::FAILURE
                }
            };
        }
        (Err(error), _) => {
            eprintln!("fotwd: {error}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(days) = days {
        settings.default_days = days;
    }
    if let Some(budget) = budget {
        settings.budget_bytes = budget as u64;
    }
    if (days.is_some() || budget.is_some())
        && let Err(error) = retention::set_settings(db, &settings)
    {
        eprintln!("fotwd: {error}");
        return ExitCode::FAILURE;
    }

    // Finish any promotion an earlier run left half-done first, or the
    // accounting below is missing whatever is still sitting in `sessions/`.
    for outcome in retention::resume_promotions(db, &data_root) {
        match outcome {
            Ok(p) => println!(
                "  archived   : {} (deferred from an earlier run)",
                p.rel_dir
            ),
            Err(e) => eprintln!("  ! could not archive a pending session: {e}"),
        }
    }

    let apply = args.iter().any(|a| a == "--apply");
    let now = fotw_store::now_ms().max(0) as u64;
    if apply && retention::recording_in_flight(root, now) {
        // Same rule the background sweeper follows, for the same reason:
        // competing for disk I/O with a live capture is how buffers get
        // dropped.
        eprintln!("fotwd: a recording is in progress — refusing to sweep.");
        eprintln!("  Retention can always wait; the meeting cannot.");
        return ExitCode::FAILURE;
    }

    let mode = if apply {
        SweepMode::Apply
    } else {
        SweepMode::DryRun
    };
    match retention::sweep(db, &data_root, now, mode) {
        Ok(report) => {
            print!("{}", report.render());
            if report.errors.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(e) => {
            eprintln!("fotwd: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[test]
fn a_retention_partial_update_refuses_to_replace_an_invalid_policy() {
    let root = tempfile::tempdir().unwrap();
    let mut db = Db::open_in_memory(&fotw_store::DbKey::from_bytes([7; 32])).unwrap();
    let key = fotwd::retention::SETTINGS_KEY;
    db.put_setting(key, "{").unwrap();
    let args = ["--days".to_owned(), "90".to_owned(), "--apply".to_owned()];
    assert_eq!(
        retention_with_db(&mut db, &root.path().join("sessions"), &args),
        ExitCode::FAILURE
    );
    assert_eq!(db.get_setting(key).unwrap().as_deref(), Some("{"));
}

/// Open the library beside the sessions, keyed from the OS keychain.
fn open_db(root: &std::path::Path) -> Result<Db, String> {
    fotwd::open_library(root)
}

fn release_unlock_review(root: &std::path::Path) -> ExitCode {
    use fotwd::release::store::{AUTO_UNLOCK_REVIEW_MIN, decision_tallies};

    let tallies =
        match open_db(root).and_then(|db| decision_tallies(db.conn()).map_err(|e| e.to_string())) {
            Ok(tallies) => tallies,
            Err(e) => {
                eprintln!("fotwd: {e}");
                return ExitCode::FAILURE;
            }
        };

    for tally in tallies {
        let total = tally.total();
        let scope = match tally.engine_id.as_deref() {
            Some(engine) => format!("Engine {engine:?}"),
            None => {
                let status = if total >= AUTO_UNLOCK_REVIEW_MIN {
                    "ready"
                } else {
                    "pending"
                };
                println!(
                    "Threshold review {status} ({total}/{AUTO_UNLOCK_REVIEW_MIN} human decisions)"
                );
                "Library".to_owned()
            }
        };
        println!(
            "{scope}: {total} human decisions, {} approved unchanged, {} approved edited, {} dropped",
            tally.approved_unchanged, tally.approved_edited, tally.dropped
        );
    }
    ExitCode::SUCCESS
}

fn list(root: PathBuf) -> ExitCode {
    let mut db = match open_db(&root) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("fotwd: {e}");
            return ExitCode::FAILURE;
        }
    };
    let meetings = match db.meetings().list(50, 0) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("fotwd: {e}");
            return ExitCode::FAILURE;
        }
    };
    if meetings.is_empty() {
        println!("  (no meetings yet)");
        return ExitCode::SUCCESS;
    }
    println!("  {:<38}  {:<9}  {:>7}  title", "id", "state", "secs");
    for m in &meetings {
        let secs = m.duration_ms.unwrap_or(0) / 1000;
        println!("  {:<38}  {:<9}  {secs:>7}  {}", m.id, m.state, m.title);
    }
    ExitCode::SUCCESS
}

/// `fotwd key set <provider>` — read a key from stdin into the keychain.
///
/// Stdin, never an argument: argv is readable by any same-user process, and a
/// key pasted onto a command line also lands in the shell history file.
/// `fotwd dedupe <meeting-id|--all> [dir] [--revert <transcript-id>]`.
///
/// Retroactive cross-leg dedupe over stored meetings: the library holds
/// transcripts persisted before the echo pass existed. Rewrites are
/// versioned — the old transcript is retained and `--revert` restores it.
fn dedupe_command(args: &[String]) -> ExitCode {
    let pos = positionals(args, &["--revert"]);
    let root = pos.get(1).map_or_else(default_root, PathBuf::from);
    let mut db = match open_db(&root) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("fotwd: {e}");
            return ExitCode::FAILURE;
        }
    };

    if let Some(transcript) = flag_value(args, "--revert") {
        let Some(meeting) = pos.first() else {
            eprintln!("usage: fotwd dedupe <meeting-id> --revert <transcript-id>");
            return ExitCode::FAILURE;
        };
        return match db.meetings().set_primary_transcript(&transcript) {
            Ok(()) => {
                println!("  reverted   : {meeting} back to transcript {transcript}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("fotwd: {e}");
                ExitCode::FAILURE
            }
        };
    }

    let targets: Vec<String> = if args.iter().any(|a| a == "--all") {
        match db.meetings().list(10_000, 0) {
            Ok(list) => list.into_iter().map(|m| m.id).collect(),
            Err(e) => {
                eprintln!("fotwd: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else if let Some(id) = pos.first() {
        vec![(*id).to_owned()]
    } else {
        eprintln!("usage: fotwd dedupe <meeting-id|--all> [dir] [--revert <transcript-id>]");
        return ExitCode::FAILURE;
    };

    let mut rewritten = 0usize;
    for meeting in &targets {
        match persist::dedupe_meeting(&mut db, meeting) {
            Ok(report) if report.dropped > 0 => {
                rewritten += 1;
                println!(
                    "  {meeting} : dropped {}/{} segments (new transcript {})",
                    report.dropped,
                    report.before,
                    report.new_transcript.as_deref().unwrap_or("?")
                );
            }
            Ok(_) => {
                if targets.len() == 1 {
                    println!("  {meeting} : clean, nothing to do");
                }
            }
            Err(e) => eprintln!("  ! {meeting}: {e}"),
        }
    }
    if targets.len() > 1 {
        println!("  {rewritten}/{} meetings rewritten", targets.len());
    }
    if rewritten > 0 {
        println!("  Old transcripts are retained; `fotwd dedupe <id> --revert <transcript-id>`");
        println!("  restores one. Summaries reference the old text until `fotwd summarize <id>`");
        println!("  is re-run, and GitHub copies update on the next manual push.");
    }
    ExitCode::SUCCESS
}

/// Report or update the summary destination, or explicitly install pinned
/// public local artifacts. Hosted destinations require recorded acknowledgement.
async fn engine_command(args: &[String]) -> ExitCode {
    use fotw_web::SummaryPolicy;
    use fotwd::engine::{CliKind, SETTINGS_KEY, SummarizeSettings};

    let root = default_root();
    #[cfg(target_os = "macos")]
    if args.first().is_some_and(|arg| arg == "download-local") {
        let result = async {
            let catalog = fotwd::local_summary::catalog::Catalog::bundled()?;
            let id = args.get(1).ok_or_else(|| {
                let ids = catalog.models().iter().map(|model| model.id.as_str()).collect::<Vec<_>>();
                format!("Choose a local summary model: {}", ids.join(", "))
            })?;
            let model = catalog.model(id).ok_or("Unknown local summary model.")?;
            if args.get(2).map(String::as_str) != Some("--i-acknowledge-download") || args.len() != 3 {
                return Err(format!(
                    "Download {} ({} model bytes, {}) from Hugging Face and the pinned llama.cpp runtime ({} bytes) from GitHub. Re-run with --i-acknowledge-download.",
                    model.label, model.download_bytes().unwrap_or_default(), model.license,
                    catalog.runtime().archive_bytes,
                ));
            }
            std::fs::create_dir_all(&root).map_err(|_| "Could not create the library directory.")?;
            let job = fotwd::local_summary::provision::begin(
                std::sync::Arc::new(catalog), id.clone(), root.clone(), |_| {},
            )?;
            job.wait().await?;
            println!("Local model installed. Select it with fotwd engine local --model {id}.");
            Ok::<_, String>(())
        }.await;
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("fotwd: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let mut db = match open_db(&root) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("fotwd: {e}");
            return ExitCode::FAILURE;
        }
    };

    let write = |db: &mut Db, settings: &SummarizeSettings| -> Result<(), String> {
        let json = serde_json::to_string(settings).map_err(|e| e.to_string())?;
        db.put_setting(SETTINGS_KEY, &json)
            .map_err(|e| e.to_string())
    };

    match args.first().map(String::as_str) {
        None => {
            let settings = SummarizeSettings::read(&db);
            if settings.policy == Some(SummaryPolicy::Off) {
                println!("  engine     : off — no summary model calls, including stored API keys");
                return ExitCode::SUCCESS;
            }
            if settings.policy == Some(SummaryPolicy::LocalOnly) {
                println!("  summary    : On this Mac");
                println!(
                    "  model      : {}",
                    settings
                        .local_model
                        .as_deref()
                        .unwrap_or("choose with fotwd engine local --model MODEL")
                );
                #[cfg(target_os = "macos")]
                println!(
                    "  package    : {}",
                    if fotwd::engine::local_package_present(&db, &settings) {
                        "installed; verified again at launch"
                    } else {
                        "setup required; use fotwd engine download-local MODEL"
                    }
                );
                return ExitCode::SUCCESS;
            }
            let has_key = settings.allows_api_key()
                && secrets::keystore().ok().is_some_and(|s| {
                    s.contains(SecretKey::ApiKey(Provider::Anthropic))
                        .unwrap_or(false)
                });
            if has_key {
                println!("  engine     : anthropic API (selected hosted destination)");
            } else if let Some(kind) = settings.selected_cli() {
                let name = kind.bare_name();
                let sub = kind.subcommand();
                // Report what enrichment will actually do, not just what was
                // configured. `resolve_binary` now probes the same install
                // spots the daemon's own resolution does (#74) — before that
                // this arm searched the *shell's* PATH, where `~/.local/bin`
                // is present, and cheerfully reported an engine the daemon
                // could not see. The one diagnostic there is lied in exactly
                // the case it exists to catch.
                match fotwd::engine::resolve_binary(&settings.binary) {
                    Some(resolved) => {
                        println!("  engine     : {name} CLI (`{}`)", resolved.display());
                        if resolved.as_os_str() != std::ffi::OsStr::new(&settings.binary) {
                            // Both, or the status names a binary the daemon is
                            // not running — a new way for it to be wrong.
                            println!(
                                "               configured as `{}`; the daemon resolves it here",
                                settings.binary
                            );
                        }
                    }
                    None => {
                        println!(
                            "  engine     : none — {name} CLI configured (`{}`), but that binary",
                            settings.binary
                        );
                        println!(
                            "               does not resolve, so meetings get a fallback title only."
                        );
                        println!(
                            "    fix: `fotwd engine {sub} --i-acknowledge-egress --binary <path>`"
                        );
                    }
                }
            } else {
                println!("  engine     : none — meetings get a local fallback title only");
                println!("    `fotwd key set anthropic`                         for the API");
                println!(
                    "    `fotwd engine claude-cli --i-acknowledge-egress`  for the Claude CLI"
                );
                println!("    `fotwd engine codex-cli --i-acknowledge-egress`   for the Codex CLI");
            }
            ExitCode::SUCCESS
        }
        Some(mode @ ("off" | "local")) => {
            let mut settings = SummarizeSettings::read(&db);
            if mode == "local" && args.len() > 1 {
                let [_, flag, id] = args else {
                    eprintln!("usage: fotwd engine local [--model MODEL]");
                    return ExitCode::FAILURE;
                };
                #[cfg(unix)]
                let known = fotwd::local_summary::catalog::Catalog::bundled()
                    .is_ok_and(|catalog| catalog.model(id).is_some());
                // The local summary runtime is Unix-only, so no model can be chosen here.
                #[cfg(not(unix))]
                let known = false;
                if flag != "--model" || !known {
                    eprintln!("fotwd: choose an exact model ID from the bundled catalog");
                    return ExitCode::FAILURE;
                }
                settings.local_model = Some(id.clone());
            }
            settings.policy = Some(if mode == "off" {
                SummaryPolicy::Off
            } else {
                SummaryPolicy::LocalOnly
            });
            settings.cli_enabled = false;
            settings.acknowledged_egress = false;
            match write(&mut db, &settings) {
                Ok(()) => {
                    println!(
                        "  summary    : {}",
                        if mode == "off" { "Off" } else { "On this Mac" }
                    );
                    println!("  Hosted requests already sent cannot be recalled.");
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("fotwd: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("anthropic") => {
            if !args.iter().any(|arg| arg == "--i-acknowledge-egress") {
                eprintln!("This sends meeting transcripts and notes to api.anthropic.com.");
                eprintln!("Re-run with --i-acknowledge-egress to select that destination.");
                return ExitCode::FAILURE;
            }
            let settings = SummarizeSettings {
                policy: Some(SummaryPolicy::Anthropic),
                cli_enabled: false,
                acknowledged_egress: true,
                ..SummarizeSettings::read(&db)
            };
            match write(&mut db, &settings) {
                Ok(()) => {
                    println!("  engine     : anthropic selected; a stored API key is required");
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("fotwd: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        Some(sub @ ("claude-cli" | "codex-cli")) => {
            // KEY-04: name the host, what leaves the device, and the provider's
            // retention/training default with a live doc link. The two CLIs
            // differ on the last point in the way that matters most — the
            // Anthropic API is no-training-by-default, while a consumer ChatGPT
            // subscription trains on conversations by default — so the codex
            // disclosure says so rather than implying "same as an API key".
            let kind = if sub == "claude-cli" {
                CliKind::Claude
            } else {
                CliKind::Codex
            };
            let cli = kind.bare_name();
            // The disclosure is the point, not a speed bump: KEY-04's duty,
            // for a path with no key to hang it on. The words live in
            // `engine.rs` because the dashboard's settings pane shows the same
            // ones, and two copies is one copy that will be wrong.
            if !args.iter().any(|a| a == "--i-acknowledge-egress") {
                for line in kind.disclosure() {
                    eprintln!("  {line}");
                }
                eprintln!();
                eprintln!("  Re-run with --i-acknowledge-egress to confirm.");
                return ExitCode::FAILURE;
            }
            let settings = SummarizeSettings {
                policy: Some(if kind == CliKind::Claude {
                    SummaryPolicy::ClaudeCli
                } else {
                    SummaryPolicy::CodexCli
                }),
                cli_enabled: true,
                acknowledged_egress: true,
                cli_kind: kind,
                local_model: SummarizeSettings::read(&db).local_model,
                binary: flag_value(args, "--binary").unwrap_or_else(|| kind.default_binary()),
            };
            match write(&mut db, &settings) {
                Ok(()) => {
                    // The same call-time probe the daemon uses, so "saved and
                    // working" here means working *there* (#74).
                    if let Some(resolved) = fotwd::engine::resolve_binary(&settings.binary) {
                        println!("  engine     : {cli} CLI (`{}`)", resolved.display());
                        if resolved.as_os_str() != std::ffi::OsStr::new(&settings.binary) {
                            println!(
                                "               configured as `{}`; the daemon resolves it here",
                                settings.binary
                            );
                        }
                        println!(
                            "  Finished meetings now get a title, a summary and action items."
                        );
                    } else {
                        // Saved, but it will not run: say that plainly rather
                        // than promising summaries the daemon cannot produce.
                        println!(
                            "  saved, but `{}` does not resolve — enrichment will",
                            settings.binary
                        );
                        println!(
                            "  report 'no engine' until it does. Pass --binary <path> to fix, e.g."
                        );
                        println!(
                            "    fotwd engine {sub} --i-acknowledge-egress --binary /full/path/to/{cli}"
                        );
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("fotwd: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Some(other) => {
            eprintln!(
                "usage: fotwd engine [off|local [--model MODEL]|download-local MODEL --i-acknowledge-download|anthropic --i-acknowledge-egress|\
                 claude-cli|codex-cli --i-acknowledge-egress [--binary <path>]]"
            );
            eprintln!("fotwd: unknown engine `{other}`");
            ExitCode::FAILURE
        }
    }
}

/// `fotwd stt [models|local|fallback [--model <name|path>] [--language <code>] | deepgram | test <wav>]`.
///
/// Which engine transcribes recordings (#33). Bare, it reports what the next
/// Start will actually use — including a configured engine that cannot run —
/// in the spirit of `fotwd engine`.
async fn stt_command(args: &[String]) -> ExitCode {
    use fotwd::stt::{SttEngine, SttSettings};

    let root = default_root();
    let data_root = data_root_of(&root);

    if args.first().map(String::as_str) == Some("models") {
        return model_setup_command(&data_root, &args[1..]).await;
    }

    if args.first().map(String::as_str) == Some("test") {
        let Some(wav) = positionals(&args[1..], &["--model", "--language"])
            .first()
            .map(PathBuf::from)
        else {
            eprintln!("usage: fotwd stt test <file.wav> [--model <name|path>] [--language <code>]");
            return ExitCode::FAILURE;
        };
        // With `--model`, a model can be tried before there is a library to
        // store a choice in; without it, the stored choice is what is tested.
        let mut settings = match flag_value(args, "--model") {
            Some(model) if fotwd::speechd::is_engine(&model) => SttSettings::default(),
            Some(model) => match resolve_model_arg(&model, &data_root) {
                Ok(path) => SttSettings {
                    model: path.to_string_lossy().into_owned(),
                    ..SttSettings::default()
                },
                Err(e) => {
                    eprintln!("fotwd: {e}");
                    return ExitCode::FAILURE;
                }
            },
            None => match open_db(&root).and_then(|db| SttSettings::read(&db)) {
                Ok(settings) => settings,
                Err(e) => {
                    eprintln!("fotwd: {e}");
                    return ExitCode::FAILURE;
                }
            },
        };
        if let Some(language) = flag_value(args, "--language") {
            settings.language = language;
        }
        return stt_test(&settings, &data_root, &wav).await;
    }

    let mut db = match open_db(&root) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("fotwd: {e}");
            return ExitCode::FAILURE;
        }
    };
    let selected = match args.first().map(String::as_str) {
        Some("local") => Some(SttEngine::Local),
        Some("fallback") => Some(SttEngine::Fallback),
        Some("deepgram") => Some(SttEngine::Deepgram),
        _ => None,
    };
    let mut settings = if let Some(engine) = selected {
        SttSettings::for_selection(&db, engine)
    } else {
        match SttSettings::read(&db) {
            Ok(settings) => settings,
            Err(error) => {
                eprintln!("fotwd: {error}");
                return ExitCode::FAILURE;
            }
        }
    };

    match args.first().map(String::as_str) {
        None => {
            print_stt_status(&settings, &data_root);
            ExitCode::SUCCESS
        }
        Some("local") | Some("fallback") => {
            let fallback = selected == Some(SttEngine::Fallback);
            if !cfg!(target_os = "macos") {
                eprintln!("fotwd: local transcription is macOS-only for now");
                return ExitCode::FAILURE;
            }
            if let Some(model) = flag_value(args, "--model") {
                settings.model = if fotwd::speechd::is_engine(&model) {
                    fotwd::speechd::ENGINE.to_owned()
                } else {
                    match resolve_model_arg(&model, &data_root) {
                        Ok(path) => path.to_string_lossy().into_owned(),
                        Err(e) => {
                            eprintln!("fotwd: {e}");
                            return ExitCode::FAILURE;
                        }
                    }
                };
            }
            if let Some(language) = flag_value(args, "--language") {
                let code = language.trim().to_ascii_lowercase();
                #[cfg(target_os = "macos")]
                if let Err(error) = fotw_stt::whisper::validate_language(Some(&code), true) {
                    eprintln!("fotwd: {}", error.message);
                    return ExitCode::FAILURE;
                }
                settings.language = if code == "auto" { String::new() } else { code };
            }
            if settings.uses_parakeet() {
                // English only, and ready means the helper loaded and warmed
                // the installed model behind its speech gate.
                if settings.language().is_some_and(|code| code != "en") {
                    eprintln!(
                        "fotwd: Parakeet Unified transcribes English only; use --language en or auto"
                    );
                    return ExitCode::FAILURE;
                }
                println!(
                    "  checking   : {} in the speech helper",
                    fotwd::speechd::ENGINE
                );
                if let Err(error) = fotwd::stt::prepare_parakeet(&data_root).await {
                    eprintln!("fotwd: {error}");
                    return ExitCode::FAILURE;
                }
                println!("  verified   : loaded and warmed up");
            } else {
                let path = settings.model_path(&data_root);
                if !check_model(&path, &data_root) {
                    return ExitCode::FAILURE;
                }
                // Validate the actual model metadata before persisting this choice.
                // Renaming an English-only model must not bypass language validation.
                #[cfg(target_os = "macos")]
                if let Err(error) = fotw_stt::WhisperEngine::new(&path, settings.language())
                    .with_speech_gate(fotwd::stt::vad_model_path(&data_root))
                    .load()
                {
                    eprintln!("fotwd: {}", error.message);
                    return ExitCode::FAILURE;
                }
                settings.model = path.to_string_lossy().into_owned();
            }
            settings.engine = if fallback {
                SttEngine::Fallback
            } else {
                SttEngine::Local
            };
            if let Err(e) = settings.write(&mut db) {
                eprintln!("fotwd: {e}");
                return ExitCode::FAILURE;
            }
            print_stt_status(&settings, &data_root);
            println!();
            if fallback {
                println!("  Meetings send audio to Deepgram until a provider failure switches");
                println!("  to local transcription for the rest of that meeting. Start prepares");
                println!("  the local backup first and refuses capture if preparation fails.");
            } else {
                println!("  Meetings started from now on are transcribed on this Mac; no audio is");
                println!("  sent to Deepgram. The model loads when you press Start, so the first");
                println!("  lines can take a few seconds longer than the rest.");
            }
            ExitCode::SUCCESS
        }
        Some("deepgram") => {
            settings.engine = SttEngine::Deepgram;
            if let Err(e) = settings.write(&mut db) {
                eprintln!("fotwd: {e}");
                return ExitCode::FAILURE;
            }
            print_stt_status(&settings, &data_root);
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!(
                "usage: fotwd stt [models|local|fallback [--model <name|path>] [--language <code>] | deepgram | \
                 test <file.wav> [--model <name|path>]]"
            );
            eprintln!("fotwd: unknown stt command `{other}`");
            ExitCode::FAILURE
        }
    }
}

/// Explicit setup runs outside the async runtime and before any library/key lookup.
async fn model_setup_command(default_data_root: &std::path::Path, args: &[String]) -> ExitCode {
    use fotwd::model_setup::{Control, Source};
    if args.is_empty() || matches!(args, [action] if action=="list") {
        println!("Speech helper models (fotw-speechd):");
        for model in fotwd::speechd::HELPER_MODELS {
            println!(
                "{}",
                fotwd::speechd::helper_model_listing(
                    model,
                    fotwd::speechd::present_model(default_data_root, model)
                )
            );
        }
        println!();
        println!("Pinned Whisper catalog: {}", fotwd::stt::MODEL_REVISION);
        println!(
            "License: MIT — https://huggingface.co/ggerganov/whisper.cpp/blob/{}/README.md",
            fotwd::stt::MODEL_REVISION
        );
        for model in fotwd::stt::KNOWN_MODELS {
            println!(
                "{}: {} bytes; {}\n  SHA-256 {}\n  {}",
                model.name,
                model.bytes,
                model.note,
                model.sha256,
                model.url()
            );
        }
        let vad = fotwd::stt::VAD_MODEL;
        println!();
        println!(
            "Speech detector, installed with every model above and required for local transcription:"
        );
        println!(
            "{}: {} bytes; {}\n  SHA-256 {}\n  {}\n  License: {} — {}",
            vad.name,
            vad.bytes,
            vad.note,
            vad.sha256,
            vad.url(),
            vad.license,
            vad.license_url()
        );
        return ExitCode::SUCCESS;
    }
    let mut options = args;
    let root = if args.len() >= 2 && args[args.len() - 2] == "--data-root" {
        options = &args[..args.len() - 2];
        match std::path::absolute(&args[args.len() - 1]) {
            Ok(path) => path,
            Err(e) => {
                eprintln!("fotwd: cannot resolve model setup root: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        default_data_root.to_owned()
    };
    let (name, source) = match options {
        [action, name] if action == "install" => (name.clone(), Source::Download),
        [action, name, path] if action == "import" => match std::path::absolute(path) {
            Ok(path) => (name.clone(), Source::Import(path)),
            Err(e) => {
                eprintln!("fotwd: cannot resolve model import: {e}");
                return ExitCode::FAILURE;
            }
        },
        _ => {
            eprintln!(
                "usage: fotwd stt models list | install <name> [--data-root <dir>] | import <name> <file|dir> [--data-root <dir>]"
            );
            return ExitCode::FAILURE;
        }
    };
    let root_for_report = root.clone();
    let setup_root = root.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut last = None;
        fotwd::model_setup::install(&root, &name, source, &Control::default(), |progress| {
            let percent = progress.bytes.saturating_mul(100) / progress.total.max(1);
            let now = (progress.phase, percent);
            if last != Some(now) {
                eprintln!(
                    "Model setup {:?}: {} / {} bytes ({percent}%)",
                    progress.phase, progress.bytes, progress.total
                );
                last = Some(now);
            }
        })
    })
    .await;
    match result {
        Ok(Ok(path))
            if path.starts_with(
                fotwd::speechd::models_root(&setup_root).join(fotwd::speechd::ENGINE),
            ) =>
        {
            println!("Verified model: {}", path.display());
            println!(
                "Parakeet Unified is installed and is the default on-device engine. Choose it in \
                 Transcription settings or with `fotwd stt local --model parakeet-unified`."
            );
            ExitCode::SUCCESS
        }
        Ok(Ok(path)) => {
            println!("Verified model: {}", path.display());
            let vad = fotwd::stt::vad_model_path(&root_for_report);
            if vad != path && vad.is_file() {
                println!("Verified speech detector: {}", vad.display());
            }
            println!(
                "Select Fully offline speech or offline backup and this path in Transcription settings. Native model/language readiness is checked before capture."
            );
            ExitCode::SUCCESS
        }
        Ok(Err(error)) => {
            eprintln!("fotwd: {error}");
            ExitCode::FAILURE
        }
        Err(_) => {
            eprintln!("fotwd: model setup worker failed; retry the explicit setup command");
            ExitCode::FAILURE
        }
    }
}

/// `--model` as a known model's name (into the models folder) or a file path.
///
/// A relative path is made absolute here, because the daemon that reads the
/// setting runs from a different working directory than this shell.
fn resolve_model_arg(model: &str, data_root: &std::path::Path) -> Result<PathBuf, String> {
    if !model.contains('/')
        && let Some(known) = fotwd::stt::known_model(model)
    {
        return Ok(fotwd::stt::models_dir(data_root).join(fotwd::stt::model_file_name(known.name)));
    }
    std::path::absolute(model).map_err(|e| format!("cannot resolve {model}: {e}"))
}

/// Verify a model, printing what was found and, when it is missing, how to
/// fetch it. `true` when it is usable.
fn check_model(path: &std::path::Path, data_root: &std::path::Path) -> bool {
    println!("  checking   : {}", path.display());
    if !check_whisper_model(path, data_root) {
        return false;
    }
    match fotwd::stt::verify_vad_model(data_root) {
        Ok(vad) => {
            println!(
                "  detector   : {} matches its published checksum",
                vad.display()
            );
            true
        }
        Err(e) => {
            eprintln!("fotwd: {e}");
            false
        }
    }
}

fn check_whisper_model(path: &std::path::Path, data_root: &std::path::Path) -> bool {
    use fotwd::stt::{KNOWN_MODELS, ModelError};

    match fotwd::stt::verify_model(path) {
        Ok(Some(known)) => {
            println!(
                "  verified   : {} matches its published checksum",
                known.name
            );
            true
        }
        Ok(None) => {
            println!("  note       : not a published model, so it was not checksum-verified");
            true
        }
        Err(ModelError::Missing(_)) => {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(fotwd::stt::known_model);
            eprintln!();
            eprintln!(
                "  Model not ready. Explicit setup downloads/imports a pinned, verified file."
            );
            if let Some(known) = name {
                eprintln!(
                    "  Install {} ({} MB, MIT) with:",
                    known.name,
                    known.bytes / 1_000_000
                );
                eprintln!("    fotwd stt models install {}", known.name);
                eprintln!(
                    "  Then choose the installed path. Setup is refused while capture owns the library."
                );
            } else {
                eprintln!("  put a ggml Whisper model at that path, or pick a published one.");
            }
            eprintln!();
            eprintln!(
                "  Published models (`--model <name>`, kept in {}):",
                fotwd::stt::models_dir(data_root).display()
            );
            for m in KNOWN_MODELS {
                eprintln!(
                    "    {:<20} {:>5} MB  {}",
                    m.name,
                    m.bytes / 1_000_000,
                    m.note
                );
            }
            false
        }
        Err(e) => {
            eprintln!("fotwd: {e}");
            false
        }
    }
}

fn print_parakeet_model() {
    println!(
        "  model      : {}@{} ({})",
        fotwd::speechd::ENGINE,
        fotwd::speechd::REVISION,
        fotwd::speechd::LICENSE
    );
}

/// What would stop Parakeet at Start, without starting the helper.
fn print_parakeet_readiness(data_root: &std::path::Path) {
    if !cfg!(target_os = "macos") {
        println!("  ! local transcription is macOS-only for now; Start is refused");
    } else if fotwd::speechd::Launch::bundled().is_err() {
        println!("  ! this build has no speech helper (fotw-speechd); Start is refused");
    } else if !fotwd::speechd::present(data_root) {
        println!("  ! the model is not installed, so Start is refused; install it with");
        println!("    `fotwd stt models install {}`", fotwd::speechd::ENGINE);
    } else if !fotwd::stt::vad_model_path(data_root).is_file() {
        println!("  ! the speech detector is missing, so Start is refused; install it with");
        println!(
            "    `fotwd stt models install {}`",
            fotwd::stt::VAD_MODEL.name
        );
    }
}

fn print_stt_status(settings: &fotwd::stt::SttSettings, data_root: &std::path::Path) {
    match settings.engine {
        fotwd::stt::SttEngine::Local if settings.uses_parakeet() => {
            println!(
                "  engine     : local — Parakeet Unified in the speech helper; meeting audio stays here"
            );
            print_parakeet_model();
            println!("  language   : en");
            print_parakeet_readiness(data_root);
        }
        fotwd::stt::SttEngine::Fallback if settings.uses_parakeet() => {
            println!(
                "  engine     : Deepgram with local backup (audio initially streams to api.deepgram.com)"
            );
            print_parakeet_model();
            print_parakeet_readiness(data_root);
        }
        fotwd::stt::SttEngine::Local => {
            let path = settings.model_path(data_root);
            println!("  engine     : local — whisper.cpp on this Mac; meeting audio stays here");
            println!("  model      : {}", path.display());
            println!(
                "  language   : {}",
                settings
                    .language()
                    .unwrap_or_else(|| "automatic (English-only models use English)".to_owned())
            );
            if !cfg!(target_os = "macos") {
                println!("  ! local transcription is macOS-only for now; meetings record");
                println!("    without a transcript");
            } else if !path.is_file() {
                println!("  ! the model file is missing, so meetings record without a transcript;");
                println!("    run `fotwd stt local` to see how to fetch it");
            } else if !fotwd::stt::vad_model_path(data_root).is_file() {
                println!(
                    "  ! the speech detector is missing, so Start is refused; install it with"
                );
                println!(
                    "    `fotwd stt models install {}`",
                    fotwd::stt::VAD_MODEL.name
                );
            }
        }
        fotwd::stt::SttEngine::Fallback => {
            let path = settings.model_path(data_root);
            println!(
                "  engine     : Deepgram with local backup (audio initially streams to api.deepgram.com)"
            );
            println!("  model      : {}", path.display());
            println!(
                "  language   : {}",
                settings.language().unwrap_or_else(|| "automatic".into())
            );
            println!("  admission  : backup model and both native states prepare before capture");
            if !cfg!(target_os = "macos")
                || !path.is_file()
                || !fotwd::stt::vad_model_path(data_root).is_file()
            {
                println!("  ! backup unavailable; Start refuses recording until repaired");
            }
        }
        fotwd::stt::SttEngine::Deepgram => {
            let has_key = secrets::keystore().ok().is_some_and(|s| {
                s.contains(SecretKey::ApiKey(Provider::Deepgram))
                    .unwrap_or(false)
            }) || std::env::var_os("DEEPGRAM_API_KEY").is_some();
            if has_key {
                println!(
                    "  engine     : deepgram — audio streams to api.deepgram.com while recording"
                );
            } else {
                println!("  engine     : deepgram — but no key is stored, so meetings record");
                println!("               without a transcript");
            }
            println!("    `fotwd stt local`   to transcribe on this Mac instead");
        }
    }
}

/// `fotwd stt test <file.wav>`: run a recording through the local engine the
/// way a meeting leg is run — same endpointer, same worker — and print what it
/// heard and how fast. Proves a model works before a meeting depends on it.
#[cfg(target_os = "macos")]
async fn stt_test(
    settings: &fotwd::stt::SttSettings,
    data_root: &std::path::Path,
    wav: &std::path::Path,
) -> ExitCode {
    use std::sync::Arc;
    use std::time::Instant;

    use fotw_pipeline::resample::{Downmixer, Resampler16k};
    use fotw_stt::{LocalStream, LocalStreamConfig, Source, WhisperEngine};

    let audio = match fotw_audio::wav::read(wav) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("fotwd: cannot read {}: {e}", wav.display());
            return ExitCode::FAILURE;
        }
    };
    let channels = audio.format.channels;
    let pcm = match Resampler16k::new(audio.format.sample_rate_hz, channels)
        .and_then(|mut r| r.process_all(&audio.samples))
    {
        Ok(resampled) => Downmixer::to_i16(&Downmixer::to_mono(&resampled, channels)),
        Err(e) => {
            eprintln!("fotwd: cannot resample {}: {e}", wav.display());
            return ExitCode::FAILURE;
        }
    };

    let loading = Instant::now();
    let engine: Arc<dyn fotw_stt::RecognizerFactory> = if settings.uses_parakeet() {
        match fotwd::stt::prepare_parakeet(data_root).await {
            Ok((engine, revision)) => {
                println!("  model      : {}@{revision}", fotwd::speechd::ENGINE);
                engine
            }
            Err(e) => {
                eprintln!("fotwd: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        let path = settings.model_path(data_root);
        if !check_model(&path, data_root) {
            return ExitCode::FAILURE;
        }
        let engine = WhisperEngine::new(&path, settings.language())
            .with_speech_gate(fotwd::stt::vad_model_path(data_root))
            .with_music_gate(fotw_stt::music::evaluation_enabled());
        if let Err(e) = engine.load() {
            eprintln!("fotwd: {e}");
            return ExitCode::FAILURE;
        }
        Arc::new(engine)
    };
    println!("  loaded     : in {:.1}s", loading.elapsed().as_secs_f64());
    println!();

    let started = Instant::now();
    let (stream, mut events) =
        LocalStream::open(LocalStreamConfig::new("stt-test", Source::System), engine);
    // In the pump's 20 ms pieces, so the endpointer sees what a meeting gives it.
    for piece in pcm.chunks(320) {
        stream.write(piece);
    }
    let (lines, status) = finish_stt_test(stream.close(), &mut events).await;

    let seconds = pcm.len() as f64 / 16_000.0;
    let took = started.elapsed().as_secs_f64();
    println!();
    println!(
        "  {lines} line(s) from {seconds:.1}s of audio in {took:.1}s ({:.1}x real time)",
        seconds / took.max(0.001)
    );
    if status != ExitCode::SUCCESS {
        eprintln!("  ! transcription diagnostic incomplete");
    } else if lines == 0 {
        println!("  (nothing recognized: is there speech in the file, and is it loud enough?)");
    }
    status
}

#[cfg(any(target_os = "macos", test))]
async fn finish_stt_test(
    close: impl std::future::Future<Output = Result<(), fotw_stt::SttError>>,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<fotw_stt::StreamEvent>,
) -> (usize, ExitCode) {
    use fotw_stt::StreamEvent;

    // A successful close acknowledges all final events. If close failed,
    // drain what is buffered without waiting on a potentially stuck worker.
    let mut status = ExitCode::SUCCESS;
    if let Err(error) = close.await {
        eprintln!("  ! could not complete transcription: {error}");
        status = ExitCode::FAILURE;
    }
    events.close();
    let mut lines = 0;
    while let Some(event) = events.recv().await {
        match event {
            StreamEvent::Final(seg) => {
                lines += 1;
                let s = seg.start_ms / 1_000;
                println!("  [{:02}:{:02}] {}", s / 60, s % 60, seg.text);
            }
            StreamEvent::Error(e) => {
                eprintln!("  ! {e}");
                status = ExitCode::FAILURE;
            }
            _ => {}
        }
    }
    (lines, status)
}

#[cfg(not(target_os = "macos"))]
async fn stt_test(
    _settings: &fotwd::stt::SttSettings,
    _data_root: &std::path::Path,
    _wav: &std::path::Path,
) -> ExitCode {
    eprintln!("fotwd: local transcription is macOS-only for now");
    ExitCode::FAILURE
}

fn key_command(args: &[String]) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("set") => {
            let Some(slug) = args.get(1) else {
                eprintln!("usage: fotwd key set <deepgram|elevenlabs|openai|anthropic|composio>");
                return ExitCode::FAILURE;
            };
            let Some(provider) = Provider::from_slug(slug) else {
                eprintln!("fotwd: unknown provider `{slug}`");
                return ExitCode::FAILURE;
            };
            let store = match secrets::keystore() {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("fotwd: no OS keychain available: {e}");
                    return ExitCode::FAILURE;
                }
            };
            eprint!(
                "paste the {} key (input is not echoed to the log): ",
                provider.display_name()
            );
            use std::io::Write;
            let _ = std::io::stderr().flush();
            let mut line = String::new();
            if std::io::stdin().read_line(&mut line).is_err() {
                eprintln!("fotwd: could not read the key");
                return ExitCode::FAILURE;
            }
            match secrets::store_key(store, provider, &line) {
                Ok(()) => {
                    println!("stored {} in the keychain", provider.display_name());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("fotwd: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("list") => {
            let store = match secrets::keystore() {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("fotwd: no OS keychain available: {e}");
                    return ExitCode::FAILURE;
                }
            };
            for p in Provider::ALL {
                let present = store
                    .contains(fotw_secrets::SecretKey::ApiKey(p))
                    .unwrap_or(false);
                println!(
                    "  {:<12} {}",
                    p.slug(),
                    if present { "configured" } else { "—" }
                );
            }
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("usage: fotwd key <set <provider> | list>");
            ExitCode::FAILURE
        }
    }
}

/// `fotwd recover [dir] [--check]` — open a library with the Recovery Key.
///
/// The command for the day the keychain is gone. It reads the key from
/// **stdin**, never from `argv`: an argument is readable by any same-user
/// process through `ps`, and a Recovery Key typed onto a command line also
/// lands in the shell history file — where it would outlive the emergency it
/// was typed for. Same reasoning as `fotwd key set`.
///
/// `--check` verifies a written-down key and changes nothing: no keychain
/// write, no rewrite of the sealed file. It is what a careful user runs a month
/// later to find out whether the card in the drawer is still good, and it has
/// to be safe to run at any time or nobody will run it.
fn recover_command(data_root: PathBuf, check_only: bool) -> ExitCode {
    use fotwd::recovery;

    let store = if check_only {
        None
    } else {
        match secrets::keystore() {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("fotwd: no OS keychain available: {e}");
                eprintln!("  The library can still be checked with --check.");
                return ExitCode::FAILURE;
            }
        }
    };

    println!("  library    : {}", data_root.join("db.sqlite3").display());
    println!();
    eprint!("  Recovery Key (fotw1-…): ");
    use std::io::Write;
    let _ = std::io::stderr().flush();
    let mut typed = String::new();
    if std::io::stdin().read_line(&mut typed).is_err() || typed.trim().is_empty() {
        eprintln!("fotwd: no Recovery Key was entered");
        return ExitCode::FAILURE;
    }

    if check_only {
        return match recovery::check(&data_root, &typed) {
            Ok(()) => {
                println!();
                println!("  ✓ that Recovery Key opens this library.");
                println!("    Nothing was changed: the keychain and the recovery file are");
                println!("    exactly as they were.");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!();
                eprintln!("fotwd: {e}");
                ExitCode::FAILURE
            }
        };
    }

    let store = store.expect("checked above");
    match recovery::recover(&data_root, store, &typed) {
        Ok(mut outcome) => {
            let count = outcome
                .db
                .meetings()
                .list(1, 0)
                .map(|m| m.len())
                .unwrap_or(0);
            println!();
            println!("  ✓ the library is open.");
            if count == 0 {
                println!("    (it contains no meetings yet)");
            }
            if outcome.key_restored_to_keychain {
                println!("    The master key has been put back in your keychain, so the next");
                println!("    run is an ordinary one and will not ask for anything.");
            }
            println!();
            println!("  Keep the Recovery Key. It is still the only backup, and this");
            println!("  keychain can be lost again.");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!();
            eprintln!("fotwd: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `fotwd retitle-legacy` — recover the meetings an older build named after
/// their opening sentence (#88).
///
/// Two halves, split by what they cost.
///
/// The **free** half runs on every invocation and needs no engine: it adopts
/// every title this daemon can prove it minted into the receipt map, which is
/// all it takes to make those meetings replaceable again. The daemon does this
/// unasked at startup, so this exists mainly for a library that is never
/// served — and because running it twice costs nothing.
///
/// The **paid** half is one engine call per meeting, and it does not happen
/// unless `--apply` says so. The bare command prints the count and the price
/// first: a command that quietly spends N API calls on somebody's library is
/// the thing #34 is about, and "N meetings" is exactly the number the user
/// needs in order to say yes.
async fn retitle_legacy_command(root: PathBuf, apply: bool) -> ExitCode {
    let mut db = match open_db(&root) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("fotwd: {e}");
            return ExitCode::FAILURE;
        }
    };

    let found = fotwd::enrich::adopt_legacy_titles(&mut db);
    for problem in &found.problems {
        eprintln!("  ! {problem}");
    }
    println!("  scanned    : {} meeting(s)", found.scanned);
    println!(
        "  adopted    : {} title(s) this machine can prove it minted",
        found.adopted.len()
    );

    if found.wearing.is_empty() {
        println!("  nothing is still wearing a first-utterance title.");
        return ExitCode::SUCCESS;
    }
    if !apply {
        println!(
            "  {} meeting(s) still carry their opening sentence as a title.",
            found.wearing.len()
        );
        println!("  They are replaceable again, so an ordinary enrichment pass will");
        println!("  improve them for free when one next reaches them. To do it now:");
        println!(
            "    fotwd retitle-legacy --apply   ({} engine call(s), one per meeting)",
            found.wearing.len()
        );
        return ExitCode::SUCCESS;
    }

    let store = match secrets::keystore() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("fotwd: no OS keychain available: {e}");
            return ExitCode::FAILURE;
        }
    };
    let problems = fotwd::enrich::retitle_meetings(&mut db, store, &found.wearing).await;
    for problem in &problems {
        eprintln!("  ! {problem}");
    }
    for meeting_id in &found.wearing {
        if let Ok(m) = db.meetings().get(meeting_id) {
            println!("  {meeting_id} : {}", m.title);
        }
    }
    if problems.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// `fotwd summarize <meeting-id>` — turn a stored transcript into a document.
///
/// Runs entirely off the library. The transcript is immutable and the summary
/// is a derived, versioned artifact, so this costs zero STT spend and can be
/// re-run with a different model or template without touching the audio.
async fn summarize_command(root: PathBuf, meeting_id: String, slug: Option<String>) -> ExitCode {
    let store = match secrets::keystore() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("fotwd: no OS keychain available: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut db = match open_db(&root) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("fotwd: {e}");
            return ExitCode::FAILURE;
        }
    };

    // A malformed template file is fatal here, never a silent fallback to the
    // default (issue #36). A user whose template did not apply and was not
    // told will believe it did.
    let set = match TemplateSet::load_or_builtin(default_templates_dir()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("fotwd: {e}");
            eprintln!("  The summary was NOT generated. Fix the template and re-run.");
            return ExitCode::FAILURE;
        }
    };
    let template = match &slug {
        Some(s) => match set.get(s) {
            Some(t) => t.into(),
            None => {
                eprintln!(
                    "fotwd: no template `{s}` in {}",
                    default_templates_dir().display()
                );
                eprintln!(
                    "  available: {}",
                    set.iter()
                        .map(|t| t.slug.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                return ExitCode::FAILURE;
            }
        },
        // The divergence from Granola worth shipping: a template can claim a
        // calendar-event-title pattern and become the default for it.
        None => match fotwd::summarize::SelectedTemplate::for_title(&mut db, &meeting_id, &set) {
            Ok(Some(t)) => t,
            Ok(None) => {
                eprintln!("fotwd: no templates are installed — run `fotwd templates install`");
                return ExitCode::FAILURE;
            }
            Err(e) => {
                eprintln!("fotwd: {e}");
                return ExitCode::FAILURE;
            }
        },
    };
    let selected = template.template();
    println!("  template   : {} ({})", selected.name, selected.slug);

    // Only for an engine billed by the token, and before anything is spent.
    let estimate = |estimate: &fotwd::summarize::Estimate| match estimate {
        Ok(cost) => {
            let dollars = |micros: i64| format!("${:.2}", micros as f64 / 1e6);
            let most = cost
                .max_cost_micros
                .map(|most| format!(", at most {}", dollars(most)))
                .unwrap_or_default();
            println!(
                "  estimate   : about {} tokens in, about {}{most}",
                cost.input_tokens,
                dollars(cost.cost_micros)
            );
        }
        Err(e) => println!("  estimate   : not available ({e})"),
    };
    match fotwd::summarize::summarize_meeting_manually(
        &mut db,
        store,
        &meeting_id,
        template,
        estimate,
    )
    .await
    {
        Ok(fotwd::summarize::ManualSummary {
            outcome: out,
            status_problem,
        }) => {
            println!("  version    : v{}", out.version);
            println!("  grounding  : {:.0}%", out.coverage * 100.0);
            println!("  items kept : {}", out.kept_items);
            if out.dropped_items > 0 {
                // Surfaced, never silent: the user should know the model
                // proposed items whose evidence did not check out.
                println!(
                    "  dropped    : {} (evidence did not check out)",
                    out.dropped_items
                );
            }
            for warning in &out.warnings {
                // Same reasoning one line up: a summary missing its structured
                // half still prints, but never silently (#75).
                println!("  warning    : {warning}");
            }
            // The meeting is repaired, so its report must stop saying it is
            // broken. Without this a hand-fixed meeting keeps `failed`
            // forever: the backfill sweeper excludes `failed` on purpose, so
            // nothing else would ever clear it, and the API and the dashboard
            // would serve "Summary failed" over a summary that is right there.
            //
            // One-way on purpose, and the asymmetry is the point (#89): the
            // `Err` arm below prints and exits without touching the report, so
            // this command can move a meeting *out* of `failed` and never into
            // it. A manual retry that fails has learned nothing the sweeper
            // does not already know, and demoting the meeting here would evict
            // it from `needing_summary`'s queue on the strength of one bad run
            // — losing the automatic retries, which is the opposite of what
            // someone reaching for this command wants. Only the daemon's own
            // pass (`enrich::enrich_meeting_with`) writes `failed`.
            //
            // The `ok` itself is written by `summarize_meeting_manually`, and
            // only while this run is the newest pass on the meeting (#335).
            if let Some(problem) = status_problem {
                eprintln!("  ! {problem}");
            }
            println!();
            for line in out.markdown.lines() {
                println!("  {line}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("fotwd: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[path = "../tests/support/retention_recovery.rs"]
mod retention_recovery;

#[test]
fn a_policy_first_saved_during_command_recovery_protects_audio() {
    let root = tempfile::tempdir().unwrap();
    let (mut db, tracks) = retention_recovery::archive_during_recovery(
        root.path(),
        r#"INSERT OR IGNORE INTO settings (key,value,updated_at,lamport,origin_device_id)
           VALUES ('retention','{"default_days":90,"budget_bytes":1073741824}',0,0,'fixture')"#,
    );
    let args = ["--apply".to_owned()];
    let result = retention_with_db(&mut db, &root.path().join("sessions"), &args);
    assert_eq!(result, ExitCode::SUCCESS);
    assert_eq!(fotwd::retention::settings(&db).unwrap().default_days, 90);
    assert!(tracks.iter().all(|track| track.is_file()));
}

#[test]
fn a_complete_update_can_repair_the_policy_without_running_retention() {
    for apply in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let residue = sessions.join("checklist.retired");
        std::fs::create_dir_all(&residue).unwrap();
        let mut db = Db::open_in_memory(&fotw_store::DbKey::from_bytes([7; 32])).unwrap();
        db.put_setting(fotwd::retention::SETTINGS_KEY, "{").unwrap();
        let mut args = vec!["--days", "90", "--budget-gib", "12"];
        if apply {
            args.push("--apply");
        }
        assert_eq!(
            retention_with_db(
                &mut db,
                &sessions,
                &args.into_iter().map(str::to_owned).collect::<Vec<_>>()
            ),
            ExitCode::SUCCESS
        );
        let policy = fotwd::retention::settings(&db).unwrap();
        assert_eq!(policy.default_days, 90);
        assert_eq!(policy.budget_bytes, 12 * 1024 * 1024 * 1024);
        assert!(residue.is_dir());
    }
}

#[test]
fn a_policy_read_failure_tells_the_user_to_retry_and_skips_recovery() {
    let root = tempfile::tempdir().unwrap();
    let sessions = root.path().join("sessions");
    let residue = sessions.join("checklist.retired");
    std::fs::create_dir_all(&residue).unwrap();
    let mut db = Db::open_in_memory(&fotw_store::DbKey::from_bytes([7; 32])).unwrap();
    db.conn()
        .execute_batch("ALTER TABLE settings RENAME TO unavailable_settings")
        .unwrap();
    let args = ["--days", "90", "--budget-gib", "12"].map(str::to_owned);
    assert_eq!(
        retention_with_db(&mut db, &sessions, &args),
        ExitCode::FAILURE
    );
    assert!(residue.is_dir());
    let error = fotwd::retention::settings(&db).unwrap_err().to_string();
    assert!(
        error.contains("Retry when the library is available"),
        "{error}"
    );
    assert!(!error.contains("--budget-gib"), "{error}");
}

#[cfg(test)]
mod stt_test_status {
    use super::finish_stt_test;
    use fotw_stt::{StreamEvent, SttError, SttErrorClass};
    use std::{future::ready, process::ExitCode};

    fn error() -> SttError {
        SttError::new(
            SttErrorClass::Server,
            "fixture",
            "synthetic inference failure",
        )
    }

    #[tokio::test]
    async fn stream_error_fails_even_when_close_succeeds() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(StreamEvent::Error(error())).unwrap();
        assert_eq!(
            finish_stt_test(ready(Ok(())), &mut rx).await.1,
            ExitCode::FAILURE
        );
    }

    #[tokio::test]
    async fn close_error_fails_without_a_stream_error() {
        let (_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert_eq!(
            finish_stt_test(ready(Err(error())), &mut rx).await.1,
            ExitCode::FAILURE
        );
    }

    #[tokio::test]
    async fn silence_succeeds_when_the_stream_closes_cleanly() {
        let (_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert_eq!(
            finish_stt_test(ready(Ok(())), &mut rx).await,
            (0, ExitCode::SUCCESS)
        );
    }

    #[tokio::test]
    async fn an_overrun_fails_even_while_the_worker_is_blocked() {
        use fotw_stt::{LocalStream, LocalStreamConfig, Recognizer, RecognizerFactory, Source};
        use std::sync::{Arc, Barrier};

        struct BlockedFactory(Arc<Barrier>);

        impl RecognizerFactory for BlockedFactory {
            fn model(&self) -> &str {
                "fixture"
            }

            fn language(&self) -> Option<&str> {
                None
            }

            fn create(&self) -> Result<Box<dyn Recognizer>, SttError> {
                self.0.wait();
                Err(error())
            }
        }

        let release = Arc::new(Barrier::new(2));
        let (stream, mut rx) = LocalStream::open(
            LocalStreamConfig::new("fixture", Source::System),
            Arc::new(BlockedFactory(release.clone())),
        );
        for _ in 0..(61 * 50) {
            stream.write(&[0; 320]);
        }
        let status = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            finish_stt_test(stream.close(), &mut rx),
        )
        .await;
        release.wait();
        assert_eq!(status.unwrap().1, ExitCode::FAILURE);
    }
}
