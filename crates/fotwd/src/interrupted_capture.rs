//! Admit stopped WALs using the saved clock, verified retained audio and canonical input.
//!
//! Compatible declared raw-processing recipes can restore verified missing
//! canonical suffixes. Older unmapped raw PCM remains validation evidence.
//! Unknown clocks and extra raw tails can be indexed as interrupted with no
//! final duration; their files remain unchanged for later reconciliation.
//! Live ownership still refuses admission. A stopped capture whose speech files
//! are missing or unusable is listed by [`kept_audio`] without a transcript.
use crate::failover::coverage::CoverageJournal;
use fotw_pipeline::{
    capture_clock::{CaptureOwner, CaptureSnapshot},
    replay::{ReplayReader, ReplaySource, ReplayWriter},
};
use fotw_stt::Source;
use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

pub(crate) struct StoppedCapture {
    pub dir: PathBuf,
    pub session: String,
    pub started: u64,
    pub ended: Option<u64>,
    pub observed_elapsed: u64,
    pub has_recording: bool,
    /// Listed only because its audio was kept; see [`AUDIO_KEPT`].
    pub audio_only: bool,
    // Hold every lease until the database projection has returned.
    _audio: Vec<ReplayWriter>,
    _journals: Vec<CoverageJournal>,
    _retained: Vec<RetainedLease>,
    // Struct fields drop in order: release the outer lease last.
    _capture: CaptureOwner,
}
struct RetainedLease(std::fs::File);
pub(crate) struct ProjectionLeases {
    _leases: Vec<RetainedLease>,
}
pub(crate) fn projection_leases(dir: &Path, session: &str) -> io::Result<ProjectionLeases> {
    Ok(ProjectionLeases {
        _leases: retained_sources(dir, session)?,
    })
}
impl Drop for RetainedLease {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

// Indexing must not repair/truncate a replay or journal. Acquire their same
// sidecar leases and validate read-only while retaining the outer capture lease.
fn retained_sources(dir: &Path, session: &str) -> io::Result<Vec<RetainedLease>> {
    let mut leases = Vec::new();
    for (name, source, replay) in [
        ("system", Source::System, ReplaySource::System),
        ("mic", Source::Mic, ReplaySource::Mic),
    ] {
        for suffix in [
            "stt16",
            "stt-coverage.jsonl",
            "stt-sealed.json",
            "stt-complete.json",
            "stt-projected.json",
            "stt-prefix-projected.json",
            "stt-processing.jsonl",
        ] {
            optional_ordinary(&dir.join(format!("{name}.{suffix}")))?;
        }
        for suffix in ["stt16.lock", "stt-coverage.jsonl.lock"] {
            let path = dir.join(format!("{name}.{suffix}"));
            optional_ordinary(&path)?;
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)?;
            file.try_lock().map_err(io::Error::from)?;
            leases.push(RetainedLease(file));
        }
        if present(&dir.join(format!("{name}.stt16")))? {
            let mut reader = ReplayReader::open(dir, session, replay)?;
            crate::failover::processing::validate(dir, session, replay, &mut reader)?;
            // The complete prefix can validate committed receipts even when
            // the last write left half a sample. Indexing never repairs it or
            // claims a final replay boundary.
            reader.sealed_end()?;
        }
        if present(&dir.join(format!("{name}.stt-coverage.jsonl")))? {
            CoverageJournal::snapshot(dir, session, source)?;
        }
    }
    Ok(leases)
}
struct Boundary {
    source: Source,
    replay: ReplaySource,
    end: u64,
}
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn ordinary(path: &Path) -> io::Result<()> {
    if !std::fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(invalid("capture evidence is not an ordinary file"));
    }
    Ok(())
}
fn optional_ordinary(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        _ => Err(invalid("capture sidecar is not an ordinary file")),
    }
}
fn present(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}
fn snapshot(dir: &Path) -> io::Result<(CaptureOwner, CaptureSnapshot)> {
    ordinary(&dir.join("manifest.json"))?;
    if std::fs::metadata(dir.join("manifest.json"))?.len() > 1024 * 1024 {
        return Err(invalid("capture manifest exceeds size bound"));
    }
    let owner = CaptureOwner::recover(dir)?;
    let proof = owner.snapshot()?;
    Ok((owner, proof))
}

/// Reconcile mapped raw input on the blocking startup worker for an existing
/// library alias. Retired raw input is never decoded from a lossy archive.
pub(crate) fn reconstruct_saved(dir: &Path, stop: &AtomicBool) -> io::Result<()> {
    if !["system", "mic"].iter().any(|s| {
        dir.join(format!("{s}.stt-raw-plan.json")).exists() && dir.join(format!("{s}.pcm")).exists()
    }) {
        return Ok(());
    }
    let (_owner, proof) = snapshot(dir)?;
    crate::raw_replay::repair(dir, &proof, stop)
}
fn boundaries(dir: &Path, proof: &CaptureSnapshot) -> io::Result<Vec<Boundary>> {
    let clock_end = proof
        .checkpoint
        .elapsed_ms
        .checked_mul(16)
        .ok_or_else(|| invalid("capture clock overflow"))?;
    let mut out = Vec::new();
    for (source, replay, name, bytes, format) in [
        (
            Source::System,
            ReplaySource::System,
            "system",
            proof.checkpoint.system_bytes,
            Some(proof.checkpoint.system_format),
        ),
        (
            Source::Mic,
            ReplaySource::Mic,
            "mic",
            proof.checkpoint.mic_bytes,
            proof.checkpoint.mic_format,
        ),
    ] {
        let journal = dir.join(format!("{name}.stt-coverage.jsonl"));
        // A recorded leg need not have been configured for transcription.
        if !present(&journal)? {
            if present(&dir.join(format!("{name}.stt16")))? {
                return Err(invalid("canonical input has no coverage identity"));
            }
            continue;
        }
        ordinary(&journal)?;
        ordinary(&dir.join(format!("{name}.stt16")))?;
        for suffix in [
            "stt16.lock",
            "stt-coverage.jsonl.lock",
            "stt-sealed.json",
            "stt-complete.json",
            "stt-projected.json",
        ] {
            optional_ordinary(&dir.join(format!("{name}.{suffix}")))?;
        }
        let raw_samples = match format {
            Some(f)
                if (4000..=768000).contains(&f.sample_rate_hz)
                    && (1..=32).contains(&f.channels) =>
            {
                u64::try_from(
                    u128::from(bytes / 2 / u64::from(f.channels)) * 16000
                        / u128::from(f.sample_rate_hz),
                )
                .map_err(|_| invalid("capture sample clock overflow"))?
            }
            None if bytes == 0 => 0,
            _ => return Err(invalid("capture has no valid source format")),
        };
        let reader = ReplayReader::open(dir, &proof.checkpoint.session_id, replay)?;
        let end = reader
            .first_sample()
            .checked_add(raw_samples)
            .ok_or_else(|| invalid("capture sample clock overflow"))?;
        if end > clock_end || reader.saved_end()? != end {
            return Err(invalid("canonical/raw duration reconciliation is required"));
        }
        reader.sealed_end()?;
        let saved = CoverageJournal::snapshot(dir, &proof.checkpoint.session_id, source)?;
        let through = saved
            .commits
            .last()
            .map_or(reader.first_sample(), |c| c.through_sample);
        if through > end || (through < end && saved.fallback.is_none()) {
            return Err(invalid("pending input has no saved local plan"));
        }
        out.push(Boundary {
            source,
            replay,
            end,
        });
    }
    Ok(out)
}

/// Whether everything retained in one leg's PCM file is padding the pump wrote
/// for time that leg never captured.
///
/// A gap is marked before its padding is written, so padding always has a
/// marker, including in recordings from before this check existed. Audio a
/// device delivered is told apart by any one of: a nonzero sample, more
/// samples than the leg's gaps account for, or a gap whose silence the device
/// delivered itself. An empty or missing file holds no recording either way.
///
/// `label` is the leg's name in its gap reasons, `system` or `mic`.
fn is_gap_padding(
    dir: &Path,
    manifest: &fotw_pipeline::wal::Manifest,
    label: &str,
    format: fotw_pipeline::wal::TrackFormat,
) -> io::Result<bool> {
    let mut file = match std::fs::File::open(dir.join(format!("{label}.pcm"))) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e),
    };
    let prefix = format!("{label}: ");
    let mut padded_ms: u64 = 0;
    for gap in &manifest.gaps {
        let Some(reason) = gap.reason.strip_prefix(&prefix) else {
            continue;
        };
        if reason == fotw_audio::supervisor::GapReason::TapStalledSilent.as_str() {
            return Ok(false);
        }
        // The marker's endpoints are each rounded down to a millisecond.
        padded_ms = padded_ms.saturating_add(gap.duration_ms() + 1);
    }
    let padded_bytes =
        u128::from(padded_ms) * u128::from(format.sample_rate_hz) * u128::from(format.channels) * 2
            / 1000;
    // Nearly every real recording ends here, without its audio being read.
    if u128::from(file.metadata()?.len()) > padded_bytes {
        return Ok(false);
    }
    let mut buffer = [0; 64 * 1024];
    loop {
        match file.read(&mut buffer)? {
            0 => return Ok(true),
            n if buffer[..n].iter().any(|byte| *byte != 0) => return Ok(false),
            _ => {}
        }
    }
}

/// Whether no device delivered any audio to this capture: what it retains is
/// silence the pump wrote for outages it recorded.
fn only_gap_padding(dir: &Path, proof: &CaptureSnapshot) -> io::Result<bool> {
    let manifest = fotw_pipeline::wal::read_manifest(dir)?;
    // Encoded tracks were verified against real frame counts, not kept as PCM.
    if manifest.encoded.is_some() {
        return Ok(false);
    }
    for (label, format) in [
        ("system", Some(proof.checkpoint.system_format)),
        ("mic", proof.checkpoint.mic_format),
    ] {
        if let Some(format) = format
            && !is_gap_padding(dir, &manifest, label, format)?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Freeze existing canonical input under all leases before projecting a stopped WAL.
/// Reconcile eligible mapped suffixes before admission. This never stamps a
/// clean manifest or guesses a capture end.
pub(crate) fn prepare(dir: &Path, stop: &AtomicBool) -> io::Result<Option<StoppedCapture>> {
    let (owner, proof) = snapshot(dir)?;
    let empty_marker = dir.join(crate::persist::NO_DELIVERED_AUDIO);
    optional_ordinary(&empty_marker)?;
    let has_raw = proof.checkpoint.system_bytes != 0
        || proof.checkpoint.mic_bytes != 0
        || proof.system_tail_bytes != 0
        || proof.mic_tail_bytes != 0;
    // The marker is written by the live finisher, so a crash before it leaves
    // only the padding itself as evidence.
    let has_recording = (has_raw && !present(&empty_marker)? && !only_gap_padding(dir, &proof)?)
        || std::fs::metadata(dir.join("stt.jsonl")).is_ok_and(|m| m.len() > 0);
    crate::raw_replay::repair(dir, &proof, stop)?;
    let clock = proof.frozen_capture_clock();
    if clock.is_none() || !has_recording {
        let retained = retained_sources(dir, &proof.checkpoint.session_id)?;
        if stop.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        return Ok(Some(StoppedCapture {
            dir: dir.to_owned(),
            session: proof.checkpoint.session_id,
            started: proof.checkpoint.started_at_ms,
            ended: clock.map(|(_, end)| end),
            observed_elapsed: proof.checkpoint.elapsed_ms,
            has_recording,
            audio_only: false,
            _audio: vec![],
            _journals: vec![],
            _retained: retained,
            _capture: owner,
        }));
    }
    let (started, ended) = clock.expect("verified frozen clock");
    let bounds = boundaries(dir, &proof)?;
    if bounds.is_empty() {
        return Err(invalid("interrupted capture has no canonical source plan"));
    }
    let mut audio = Vec::new();
    let mut journals = Vec::new();
    // Acquire ALL source leases and validate before changing any seal or SQL row.
    for boundary in &bounds {
        if stop.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let session = &proof.checkpoint.session_id;
        let replay = boundary.replay;
        let writer = ReplayWriter::resume_validated(dir, session, replay, |reader| {
            crate::failover::processing::validate(dir, session, replay, reader).map(|_| ())
        })?;
        let journal = CoverageJournal::open(dir, &proof.checkpoint.session_id, boundary.source)?;
        if writer.end_sample() != boundary.end || journal.committed_through() > boundary.end {
            return Err(invalid("source changed during recovery admission"));
        }
        audio.push(writer);
        journals.push(journal);
    }
    for writer in &mut audio {
        if stop.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        writer.seal()?;
    }
    Ok(Some(StoppedCapture {
        dir: dir.to_owned(),
        session: proof.checkpoint.session_id,
        started,
        ended: Some(ended),
        observed_elapsed: proof.checkpoint.elapsed_ms,
        has_recording,
        audio_only: false,
        _capture: owner,
        _audio: audio,
        _journals: journals,
        _retained: vec![],
    }))
}

/// What a listed recording without a usable transcript says about itself.
pub(crate) const AUDIO_KEPT: &str = "This recording was cut off before it was saved. Its audio was kept, but there is no usable transcript. Nothing was transcribed or sent.";

/// Whether [`prepare`] failed on what the speech files hold, and not because
/// something is using them or the disk could not be read just now.
pub(crate) fn speech_is_unusable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::InvalidData | io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof
    )
}

/// A stopped capture that [`prepare`] refused, if its audio is there and
/// nothing owns it. Reads only: no speech file is trusted, repaired or sealed.
///
/// # Errors
/// The audio or its clock cannot be verified, something still uses the
/// capture, or a meeting already claimed it.
pub(crate) fn kept_audio(dir: &Path) -> io::Result<Option<StoppedCapture>> {
    let (owner, proof) = snapshot(dir)?;
    let manifest = fotw_pipeline::wal::read_manifest(dir)?;
    if manifest.claim.is_some() {
        return Err(invalid("capture already belongs to a meeting"));
    }
    let Some((started, _)) = proof.frozen_capture_clock() else {
        return Err(invalid("capture has no Stop proof"));
    };
    let has_audio = proof.checkpoint.system_bytes != 0 || proof.checkpoint.mic_bytes != 0;
    if !has_audio
        || present(&dir.join(crate::persist::NO_DELIVERED_AUDIO))?
        || only_gap_padding(dir, &proof)?
    {
        return Ok(None);
    }
    let mut retained = Vec::new();
    for source in ["system", "mic"] {
        for suffix in ["stt16.lock", "stt-coverage.jsonl.lock"] {
            let path = dir.join(format!("{source}.{suffix}"));
            if !present(&path)? {
                continue;
            }
            ordinary(&path)?;
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)?;
            file.try_lock().map_err(io::Error::from)?;
            retained.push(RetainedLease(file));
        }
    }
    Ok(Some(StoppedCapture {
        dir: dir.to_owned(),
        session: proof.checkpoint.session_id,
        started,
        // The end is known, but a final clock would promise a transcript.
        ended: None,
        observed_elapsed: proof.checkpoint.elapsed_ms,
        has_recording: true,
        audio_only: true,
        _audio: vec![],
        _journals: vec![],
        _retained: retained,
        _capture: owner,
    }))
}

/// Whether a capture saved without a final clock was listed by [`kept_audio`].
/// Every other one has no exact Stop proof, and its files never change.
pub(crate) fn is_audio_only(owner: &CaptureOwner) -> io::Result<bool> {
    Ok(owner.snapshot()?.frozen_capture_clock().is_some())
}

/// Retain capture ownership throughout local inference for an imported unfinished WAL.
pub(crate) fn own_retained(dir: &Path, started: u64) -> io::Result<CaptureOwner> {
    let (owner, _) = snapshot(dir)?;
    verify_retained(dir, &owner, started)?;
    Ok(owner)
}

pub(crate) fn verify_retained(dir: &Path, owner: &CaptureOwner, started: u64) -> io::Result<()> {
    let proof = owner.snapshot()?;
    if proof.checkpoint.started_at_ms != started
        || dir.file_name().and_then(|name| name.to_str())
            != Some(proof.checkpoint.session_id.as_str())
    {
        return Err(invalid("retained capture identity changed"));
    }
    Ok(())
}

/// Retain capture ownership throughout local inference for an imported unfinished WAL.
pub(crate) fn own_stopped(dir: &Path, started: u64, ended: u64) -> io::Result<CaptureOwner> {
    let (owner, proof) = snapshot(dir)?;
    verify_stopped_snapshot(dir, &proof, started, ended)?;
    Ok(owner)
}

/// Revalidate a capture whose lease is already retained outside the async runtime.
pub(crate) fn verify_stopped(
    dir: &Path,
    owner: &CaptureOwner,
    started: u64,
    ended: u64,
) -> io::Result<()> {
    verify_stopped_snapshot(dir, &owner.snapshot()?, started, ended)
}
fn verify_stopped_snapshot(
    dir: &Path,
    proof: &CaptureSnapshot,
    started: u64,
    ended: u64,
) -> io::Result<()> {
    if proof.frozen_capture_clock() != Some((started, ended)) {
        return Err(invalid("saved capture clock has no matching Stop proof"));
    }
    if dir.file_name().and_then(|s| s.to_str()) != Some(proof.checkpoint.session_id.as_str()) {
        return Err(invalid("capture lease belongs to another session"));
    }
    for bound in boundaries(dir, proof)? {
        if ReplayReader::open(dir, &proof.checkpoint.session_id, bound.replay)?.sealed_end()?
            != Some(bound.end)
        {
            return Err(invalid("interrupted input has not been frozen"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod processing_tests {
    use super::*;
    use crate::failover::{
        coverage::EngineDescriptor,
        processing::{Descriptor, Journal},
    };
    use fotw_pipeline::{aec::OutputKind, wal::SessionWal};

    #[test]
    fn frozen_processing_evidence_is_validated_before_any_seal_is_written() {
        for fault in ["missing", "changed", "valid"] {
            let root = tempfile::tempdir().unwrap();
            let mut wal = SessionWal::create(root.path(), 16000, 1).unwrap();
            let dir = wal.dir().to_path_buf();
            let session = wal.manifest().id.clone();
            wal.write_system(&[0.25; 160]).unwrap();
            wal.checkpoint_capture(10, true).unwrap();
            drop(wal);
            let descriptor = Descriptor {
                backend: "fixture-aec".into(),
                version: "1.0".into(),
                profile: "profile-v1".into(),
            };
            let mut audio = ReplayWriter::create_with_processing(
                &dir,
                &session,
                ReplaySource::System,
                0,
                &descriptor.fingerprint().unwrap(),
            )
            .unwrap();
            let mut processing =
                Journal::create(&dir, &session, ReplaySource::System, 0, descriptor).unwrap();
            processing
                .record(1, 0, OutputKind::Cleaned, &[2000; 160])
                .unwrap();
            processing.sync().unwrap();
            audio.append(&[2000; 160]).unwrap();
            audio.sync().unwrap();
            drop(audio);
            drop(processing);
            let mut coverage = CoverageJournal::create(
                &dir,
                &session,
                Source::System,
                EngineDescriptor {
                    provider: "deepgram".into(),
                    model: "nova-3".into(),
                    revision: None,
                    capabilities: fotw_stt::SttCapabilities::deepgram(),
                },
            )
            .unwrap();
            coverage.commit(0, 0, 160, vec![]).unwrap();
            drop(coverage);
            let sidecar = dir.join("system.stt-processing.jsonl");
            match fault {
                "missing" => std::fs::remove_file(&sidecar).unwrap(),
                "changed" => std::fs::write(&sidecar, b"corrupt evidence\n").unwrap(),
                _ => {}
            }
            let audio_before = std::fs::read(dir.join("system.stt16")).unwrap();
            let coverage_before = std::fs::read(dir.join("system.stt-coverage.jsonl")).unwrap();
            let evidence_before = std::fs::read(&sidecar).ok();
            let result = prepare(&dir, &AtomicBool::new(false));
            if fault == "valid" {
                assert!(result.unwrap().is_some());
                assert!(dir.join("system.stt-sealed.json").exists());
            } else {
                assert!(
                    result.is_err(),
                    "{fault} processing evidence was admitted for frozen capture"
                );
                assert!(!dir.join("system.stt-sealed.json").exists());
            }
            assert_eq!(
                std::fs::read(dir.join("system.stt16")).unwrap(),
                audio_before
            );
            assert_eq!(
                std::fs::read(dir.join("system.stt-coverage.jsonl")).unwrap(),
                coverage_before
            );
            assert_eq!(std::fs::read(sidecar).ok(), evidence_before);
        }
    }
}
