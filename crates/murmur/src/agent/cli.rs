//! `murmur speak`, `murmur mcp` and `murmur agent voice`.
use super::{audiobook, doc_text, history, mcp, speech, synth, talk};
use std::io::Read;

pub const USAGE: &str = "speak   --stream (piped sentences) or [--speed 0.75..2] [--text TEXT] (or pipe text) reads text aloud\nmcp     Serve speak, stop_speaking, audiobook, current_time and session_history to Codex/Claude over stdio\naudiobook DOC [-o PATH]  renders a .txt/.md/.html/.rtf/.docx document to one .m4a (default ~/Downloads)\nagent   voice status|system|deepgram [MODEL]|speed N   the voice agents speak with\nagent   sessions | send UUID TEXT | talk UUID (hands-free Codex, macOS)\n\nHold Control+Option to dictate a message the agent should answer aloud.";

pub fn main(command: &str, args: &[String]) -> Result<(), String> {
    match command {
        "speak" => speak(args),
        "mcp" => {
            let tools = std::sync::Arc::new(mcp::System::default());
            let served = mcp::serve(std::io::stdin().lock(), std::io::stdout(), tools.clone());
            // Nobody is left to call stop_speaking once the client hangs up
            // or the connection fails.
            mcp::Tools::stop(tools.as_ref());
            served
        }
        "agent" => agent(args),
        "audiobook" => {
            println!("{}", render_audiobook(args)?.display());
            Ok(())
        }
        _ => Err("Unknown command; use --help".into()),
    }
}

fn agent(args: &[String]) -> Result<(), String> {
    let home = || {
        std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .ok_or("Cannot locate home directory")
    };
    match args.first().map(String::as_str) {
        Some("sessions") if args.len() == 1 => {
            print!("{}", history::dashboard(&home()?));
            Ok(())
        }
        Some("send") if args.len() >= 3 => {
            talk::send(&home()?, &args[1], &args[2..].join(" "))?;
            println!("Queued.");
            Ok(())
        }
        Some("talk") if args.len() == 2 => talk::run(&home()?, &args[1]),
        Some("send" | "talk" | "sessions") => {
            Err("Usage: murmur agent sessions | send UUID TEXT | talk UUID".into())
        }
        Some("voice") => {
            println!(
                "{}",
                speech::command(&args[1..], &speech::Settings::path()?)?
            );
            Ok(())
        }
        _ => Err(speech::VOICE_USAGE.into()),
    }
}

/// `--speed N` and `--text …`; otherwise stdin, then remaining arguments.
pub fn speak_args(
    args: &[String],
    stdin: impl FnOnce() -> Option<String>,
) -> Result<(String, Option<f32>), String> {
    let mut rest = Vec::new();
    let mut speed = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--speed" => {
                let value = args
                    .get(i + 1)
                    .ok_or("Use --speed with 0.75, 1, 1.25, 1.5, 1.75 or 2")?;
                speed =
                    Some(speech::speed(value.parse::<f64>().map_err(
                        |_| "Use a speed of 0.75, 1, 1.25, 1.5, 1.75 or 2",
                    )?)?);
                i += 2;
            }
            "--text" => return Ok((args[i + 1..].join(" "), speed)),
            _ => {
                rest.push(args[i].clone());
                i += 1;
            }
        }
    }
    if rest.is_empty() {
        return Ok((stdin().unwrap_or_default(), speed));
    }
    Ok((rest.join(" "), speed))
}

pub const AUDIOBOOK_USAGE: &str = "Usage: murmur audiobook DOC [-o PATH]";

/// `murmur audiobook DOC [-o PATH]`: renders with the agent voice settings
/// (Offline-all and a missing Deepgram key use the macOS voice).
fn render_audiobook(args: &[String]) -> Result<std::path::PathBuf, String> {
    let (doc, chosen) = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [doc] => (doc, None),
        [doc, "-o", out] | ["-o", out, doc] => (doc, Some(std::path::Path::new(out))),
        _ => return Err(AUDIOBOOK_USAGE.into()),
    };
    let doc = std::path::Path::new(doc);
    let text = doc_text::extract(doc, &synth::Process)?;
    speech::validate_text(&text).map_err(|_| "The document is empty")?;
    let home =
        std::path::PathBuf::from(std::env::var_os("HOME").ok_or("Cannot locate home directory")?);
    let out = audiobook::output_path(doc, chosen, &home.join("Downloads"), &|_| false);
    let (settings, offline) = speech::saved()?;
    let engine = speech::engine(&settings, offline, || {
        crate::config::load().map(|credentials| credentials.key)
    });
    eprintln!("Rendering with {}…", engine.label());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Cannot start speech runtime")?
        .block_on(audiobook::render(&text, &engine, &synth::Process, &out))?;
    Ok(out)
}

/// All of piped text, however long (nolanmak/murmur-deprecated#123).
pub fn read_text(mut input: impl Read) -> Option<String> {
    let mut text = String::new();
    input.read_to_string(&mut text).ok()?;
    Some(text)
}

fn speak(args: &[String]) -> Result<(), String> {
    if args == ["--stream"] {
        let queue = super::queue::Queue::system();
        let mut any = false;
        let result = talk::stream(std::io::stdin().lock(), |sentence| {
            any = true;
            queue.enqueue(sentence, None);
        });
        if result.is_err() {
            queue.stop();
        }
        queue.idle();
        result?;
        return if any {
            queue.check_playback()
        } else {
            Err("Speech text must not be empty".into())
        };
    }
    let (text, speed) = speak_args(args, || {
        use std::io::IsTerminal;
        let stdin = std::io::stdin();
        if stdin.is_terminal() {
            return None;
        }
        read_text(stdin)
    })?;
    speech::validate_text(&text)?;
    let voice = speech::Voicebox::system().speak(&text, speed)?;
    println!("Spoken ({voice}).");
    Ok(())
}
