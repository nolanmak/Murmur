//! `murmur speak`, `murmur mcp` and `murmur agent voice`.
use super::{audiobook, doc_text, mcp, speech, synth};
use std::io::Read;

pub const USAGE: &str = "speak   [--speed 0.75..2] [--text TEXT] (or pipe text) reads text aloud\nmcp     Serve speak, stop_speaking, audiobook, current_time and session_history to Codex/Claude over stdio\naudiobook DOC [-o PATH]  renders a .txt/.md/.html/.rtf/.docx document to one .m4a (default ~/Downloads)\nagent   voice status|system|deepgram [MODEL]|speed N   the voice agents speak with\n        sessions [--socket PATH]   list Codex sessions\n        listen UUID [--socket PATH]   start hands-free Codex voice\n\nHold Control+Option to dictate a message the agent should answer aloud.";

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
    match args.first().map(String::as_str) {
        Some("voice") => {
            println!(
                "{}",
                speech::command(&args[1..], &speech::Settings::path()?)?
            );
            Ok(())
        }
        #[cfg(unix)]
        Some("sessions") => {
            let socket = agent_socket(&args[1..])?;
            crate::capture::block_on_detached(super::codex::list(&socket))?
        }
        #[cfg(target_os = "macos")]
        Some("listen") => {
            let thread = args
                .get(1)
                .filter(|id| super::history::is_uuid(id))
                .ok_or("Usage: murmur agent listen UUID [--socket PATH]")?;
            let socket = agent_socket(&args[2..])?;
            crate::capture::block_on_detached(super::hands_free::run(&socket, thread))?
        }
        #[cfg(not(target_os = "macos"))]
        Some("listen") => Err("Hands-free microphone capture requires macOS".into()),
        _ => Err(
            "Usage: murmur agent voice … | sessions [--socket PATH] | listen UUID [--socket PATH]"
                .into(),
        ),
    }
}

#[cfg(unix)]
fn agent_socket(args: &[String]) -> Result<std::path::PathBuf, String> {
    match args {
        [] => super::codex::socket_path(None),
        [flag, path] if flag == "--socket" => super::codex::socket_path(Some(path)),
        _ => Err("Pass an optional --socket PATH".into()),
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

/// All of piped text, however long (#123).
pub fn read_text(mut input: impl Read) -> Option<String> {
    let mut text = String::new();
    input.read_to_string(&mut text).ok()?;
    Some(text)
}

fn speak(args: &[String]) -> Result<(), String> {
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
