//! Offline WER regression using the whisper.cpp v1.9.1 JFK clip and local
//! English Whisper weights (see docs/benchmarks/small-en-m4-smoke.md).
//! Set FOTW_TAP_WER_WAV and FOTW_WHISPER_ENGLISH_MODEL to local files, then run
//! `cargo test -p fotw-stt --features local-whisper --test tap_level_wer -- --ignored`.
//! The two inputs simulate stereo-output and eight-output routes with 0 and
//! -12.04 dB of attenuation before applying the production tap normalizer.
#![cfg(all(target_os = "macos", feature = "local-whisper"))]

#[path = "support/wer.rs"]
mod wer;

use fotw_audio::{tap_level::TapLevel, wav};
use fotw_stt::{WhisperEngine, local::RecognizerFactory};
use sha2::{Digest, Sha256};
use std::{fs, path::PathBuf};

const REFERENCE: &str = "And so, my fellow Americans, ask not what your country can do for you. \
                        Ask what you can do for your country.";

fn fixture_path(variable: &str) -> PathBuf {
    std::env::var_os(variable)
        .unwrap_or_else(|| panic!("set {variable} to a local file"))
        .into()
}

#[test]
#[ignore = "requires the local JFK WAV fixture and English Whisper model"]
fn tap_output_route_wer_is_within_two_percentage_points() {
    let model = fixture_path("FOTW_WHISPER_ENGLISH_MODEL");
    let fixture = fs::read(fixture_path("FOTW_TAP_WER_WAV")).unwrap();
    let digest: String = Sha256::digest(&fixture)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(
        digest, "59dfb9a4acb36fe2a2affc14bacbee2920ff435cb13cc314a08c13f66ba7860e",
        "expected the pinned JFK WAV fixture",
    );
    let wav = wav::parse(&fixture).unwrap();
    assert_eq!(wav.format.channels, 1);
    assert_eq!(wav.format.sample_rate_hz, 16_000);
    let pcm = wav.samples;

    let engine = WhisperEngine::new(model, Some("en".into()));
    let [speakers_wer, interface_wer] = [1.0, 0.25].map(|attenuation| {
        let mut level = TapLevel::default();
        let mut input = [0.0; 160];
        let mut normalized = vec![0.0; pcm.len()];
        for (src, dst) in pcm.chunks(160).zip(normalized.chunks_mut(160)) {
            for (sample, scaled) in src.iter().zip(&mut input) {
                *scaled = sample * attenuation;
            }
            level.process(&input[..src.len()], dst, src.len() as f64 / 16_000.0, 1);
        }
        let transcript = engine
            .create()
            .unwrap()
            .transcribe(&normalized)
            .unwrap()
            .into_iter()
            .map(|segment| segment.text)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(!transcript.trim().is_empty(), "fixture produced no speech");
        wer::word_error_rate(REFERENCE, &transcript)
    });
    assert!(speakers_wer <= 0.25, "speaker WER {speakers_wer:.3}");
    assert!(
        (speakers_wer - interface_wer).abs() <= 0.02,
        "speaker WER {speakers_wer:.3}, interface WER {interface_wer:.3}",
    );
}
