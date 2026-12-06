use std::{fs, process::Command};

use fotw_audio::{SampleFormat, StreamFormat, wav};
use fotw_pipeline::wal::{SessionState, SessionWal, SttRecord, TrackFormat};

fn fotw(args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_fotw"))
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn file_recording_reaches_transcription_and_summary_without_devices() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("meeting.wav");
    fs::write(
        &input,
        wav::encode_i16(
            StreamFormat::new(16_000, 1, SampleFormat::I16),
            &vec![0.25; 32_000],
        ),
    )
    .unwrap();
    let path = fotw(&[
        "record",
        "--backend",
        "file",
        "--input",
        input.to_str().unwrap(),
        "--duration",
        "1s",
        "--speed",
        "50x",
        "--output",
        temp.path().to_str().unwrap(),
        "--provider",
        "mock",
    ]);
    let dir = std::path::Path::new(path.trim());
    let state = SessionState::read(dir).unwrap();
    assert!(state.is_finalized());
    assert_eq!(state.system_frames, 16_000);
    assert_eq!(state.mic_frames, 0);
    assert!(
        fs::read_to_string(dir.join("transcript.jsonl"))
            .unwrap()
            .contains("Mock speech")
    );
    assert!(
        fs::read_to_string(dir.join("summary.md"))
            .unwrap()
            .contains("Mock")
    );
    assert!(
        fotw(&["transcribe", input.to_str().unwrap(), "--provider", "mock"])
            .contains("Mock speech")
    );
}

#[test]
fn recovery_preserves_saved_finals_and_batches_only_uncovered_pcm() {
    let temp = tempfile::tempdir().unwrap();
    let mut wal =
        SessionWal::create_with_formats(temp.path(), TrackFormat::new(16_000, 1), None).unwrap();
    wal.write_system(&vec![0.25; 48_000]).unwrap();
    wal.append_stt(&SttRecord {
        seq: 0,
        t0_ms: 1000,
        t1_ms: 2000,
        text: "Already saved".into(),
        audio_byte_offset: 32_000,
    })
    .unwrap();
    let dir = wal.dir().to_owned();
    wal.flush().unwrap();
    drop(wal);
    let journal = dir.join("stt.jsonl");
    use std::io::Write;
    fs::OpenOptions::new()
        .append(true)
        .open(&journal)
        .unwrap()
        .write_all(b"{\"text\":\"\xe2")
        .unwrap();
    let original = fs::read(&journal).unwrap();
    let args = ["recover", dir.to_str().unwrap(), "--provider", "mock"];
    fotw(&args);
    let output = fs::read_to_string(dir.join("transcript.jsonl")).unwrap();
    let records: Vec<SttRecord> = output
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        records
            .iter()
            .map(|r| (r.t0_ms, r.t1_ms))
            .collect::<Vec<_>>(),
        [(0, 1000), (1000, 2000), (2000, 3000)]
    );
    assert_eq!(records[1].text, "Already saved");
    fotw(&args);
    assert_eq!(
        fs::read_to_string(dir.join("transcript.jsonl")).unwrap(),
        output
    );
    assert_eq!(fs::read(journal).unwrap(), original);
}

#[test]
fn recovery_refuses_a_session_still_owned_by_capture() {
    let temp = tempfile::tempdir().unwrap();
    let wal =
        SessionWal::create_with_formats(temp.path(), TrackFormat::new(16_000, 1), None).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_fotw"))
        .args(["recover", wal.dir().to_str().unwrap(), "--provider", "mock"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("capture lease"));
    assert!(!wal.dir().join("transcript.jsonl").exists());
}
