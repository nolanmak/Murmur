//! Text to one audiobook file (nolanmak/murmur-deprecated#123): each chunk is synthesized to PCM and
//! appended to a temp WAV, which `afconvert` encodes as AAC in an .m4a.
//! The book appears at its path only when complete; a failed render
//! leaves nothing behind.
use super::{
    speech::{self, Engine},
    synth::{self, Run},
};
use std::{
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

pub async fn render(text: &str, engine: &Engine, run: &dyn Run, out: &Path) -> Result<(), String> {
    let text = speech::validate_text(text)?;
    let dir = match out.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(dir).map_err(|_| "Cannot create the audiobook folder")?;
    // The encoded book sits beside its destination so the final rename
    // stays on one disk; the large WAV stays in the private temp folder.
    let temp = |suffix: &str, folder: &Path| {
        tempfile::Builder::new()
            .prefix(".murmur-audiobook-")
            .suffix(suffix)
            .tempfile_in(folder)
            .map_err(|_| "Cannot create the audiobook file".to_string())
    };
    let mut wav = temp(".wav", &std::env::temp_dir())?;
    let write_err = |_| "Cannot write the audiobook".to_string();
    wav.write_all(&header(0)).map_err(write_err)?;
    let max = match engine {
        Engine::Deepgram { .. } => speech::DEEPGRAM_CHUNK,
        Engine::System => speech::SYSTEM_CHUNK,
    };
    let mut length: u64 = 0;
    for part in speech::chunks(text, max) {
        let pcm = synth::synthesize(engine, run, &part).await?;
        wav.write_all(&pcm).map_err(write_err)?;
        length += pcm.len() as u64;
    }
    // A WAV holds at most 4 GiB of samples: about 24 hours at 24 kHz.
    let length = u32::try_from(length)
        .ok()
        .filter(|l| *l <= u32::MAX - 36)
        .ok_or("The audiobook is longer than 24 hours; split the document")?;
    wav.seek(SeekFrom::Start(0)).map_err(write_err)?;
    wav.write_all(&header(length)).map_err(write_err)?;
    wav.as_file().sync_all().map_err(write_err)?;
    let m4a = temp(".m4a", dir)?;
    run.run(
        Path::new("/usr/bin/afconvert"),
        &[
            "-f".into(),
            "m4af".into(),
            "-d".into(),
            "aac".into(),
            speech::path_arg(wav.path()),
            speech::path_arg(m4a.path()),
        ],
    )
    .map_err(|_| "Cannot encode the audiobook")?;
    m4a.persist_noclobber(out)
        .map_err(|_| "Cannot save the audiobook (does the file already exist?)")?;
    Ok(())
}

/// A 44-byte header for 24 kHz mono 16-bit PCM with `length` sample bytes.
fn header(length: u32) -> [u8; 44] {
    let rate = synth::SAMPLE_RATE;
    let mut h = [0u8; 44];
    let mut put = |at: usize, bytes: &[u8]| h[at..at + bytes.len()].copy_from_slice(bytes);
    put(0, b"RIFF");
    put(4, &(36 + length).to_le_bytes());
    put(8, b"WAVEfmt ");
    put(16, &16u32.to_le_bytes());
    put(20, &1u16.to_le_bytes()); // PCM
    put(22, &1u16.to_le_bytes()); // mono
    put(24, &rate.to_le_bytes());
    put(28, &(rate * 2).to_le_bytes());
    put(32, &2u16.to_le_bytes());
    put(34, &16u16.to_le_bytes());
    put(36, b"data");
    put(40, &length.to_le_bytes());
    h
}

/// `chosen`, or `<downloads>/<doc stem>-audiobook.m4a`; an existing file,
/// or one `taken` by a render still in progress, is never reused: `-1`,
/// `-2`, … is added instead.
pub fn output_path(
    doc: &Path,
    chosen: Option<&Path>,
    downloads: &Path,
    taken: &dyn Fn(&Path) -> bool,
) -> PathBuf {
    let free = |path: &Path| !path.exists() && !taken(path);
    let base = match chosen {
        Some(path) => path.to_path_buf(),
        None => {
            let stem = doc
                .file_stem()
                .map(|s| s.to_string_lossy())
                .unwrap_or_default();
            downloads.join(format!("{stem}-audiobook.m4a"))
        }
    };
    if free(&base) {
        return base;
    }
    let stem = base
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let extension = base
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_else(|| "m4a".into());
    (1..)
        .map(|n| base.with_file_name(format!("{stem}-{n}.{extension}")))
        .find(|candidate| free(candidate))
        .unwrap_or(base)
}
