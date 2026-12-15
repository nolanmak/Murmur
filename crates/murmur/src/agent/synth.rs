//! One chunk of text to raw audio, without playback (nolanmak/murmur-deprecated#123): 24 kHz mono
//! signed 16-bit little-endian PCM from either voice, so chunks from one
//! document can be joined into a single file. Text is never logged.
use super::speech::{self, Engine};
use std::path::Path;

pub const SAMPLE_RATE: u32 = 24_000;
const DEEPGRAM_FORMAT: &str = "encoding=linear16&sample_rate=24000&container=none";

/// Runs a fixed system program to completion. Tests use a fake.
pub trait Run: Send + Sync {
    fn run(&self, program: &Path, args: &[String]) -> Result<(), String>;
}

/// Runs the program as a child process with no terminal I/O.
pub struct Process;
impl Run for Process {
    fn run(&self, program: &Path, args: &[String]) -> Result<(), String> {
        let status = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_err(|_| "Cannot start speech synthesis")?;
        if !status.success() {
            return Err("Speech synthesis failed".into());
        }
        Ok(())
    }
}

/// PCM for one chunk of text (keep it within the engine's chunk size).
pub async fn synthesize(engine: &Engine, run: &dyn Run, text: &str) -> Result<Vec<u8>, String> {
    let text = speech::validate_text(text)?;
    let pcm = match engine {
        Engine::Deepgram { base, key, model } => {
            speech::valid_model(model)?;
            speech::deepgram(&speech::client()?, base, key, model, DEEPGRAM_FORMAT, text).await?
        }
        Engine::System => {
            let input = speech::private_file(text.as_bytes(), "txt")?;
            let output = speech::private_file(&[], "wav")?;
            run.run(
                Path::new("/usr/bin/say"),
                &[
                    "--file-format=WAVE".into(),
                    format!("--data-format=LEI16@{SAMPLE_RATE}"),
                    "-o".into(),
                    speech::path_arg(output.path()),
                    "-f".into(),
                    speech::path_arg(input.path()),
                ],
            )?;
            let wav = std::fs::read(output.path()).map_err(|_| "Cannot read synthesized speech")?;
            wav_data(&wav)?.to_vec()
        }
    };
    if pcm.len() % 2 != 0 {
        return Err("Speech audio is not 16-bit PCM".into());
    }
    Ok(pcm)
}

/// The sample bytes of a 24 kHz mono 16-bit PCM WAV; any other format is
/// refused. Skips chunks such as `say`'s FLLR padding.
pub fn wav_data(wav: &[u8]) -> Result<&[u8], String> {
    let bad = || "Synthesized speech is not 24 kHz mono 16-bit WAV".to_string();
    if wav.len() < 12 || &wav[..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return Err(bad());
    }
    let (mut at, mut format_ok) = (12, false);
    while at + 8 <= wav.len() {
        let id = &wav[at..at + 4];
        let len = u32::from_le_bytes(wav[at + 4..at + 8].try_into().map_err(|_| bad())?) as usize;
        let body = wav.get(at + 8..at + 8 + len).ok_or_else(bad)?;
        match id {
            b"fmt " if body.len() >= 16 => {
                let u16_at = |i: usize| u16::from_le_bytes([body[i], body[i + 1]]);
                let rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
                format_ok =
                    u16_at(0) == 1 && u16_at(2) == 1 && rate == SAMPLE_RATE && u16_at(14) == 16;
            }
            b"data" if format_ok => return Ok(body),
            b"data" => return Err(bad()),
            _ => {}
        }
        at += 8 + len + (len & 1);
    }
    Err(bad())
}
