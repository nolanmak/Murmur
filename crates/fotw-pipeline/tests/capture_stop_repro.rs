use fotw_pipeline::wal::{SessionState, SessionWal};

#[test]
fn clean_finalize_uses_frozen_capture_end_in_manifest() -> std::io::Result<()> {
    let root = tempfile::tempdir()?;
    let mut wal = SessionWal::create(root.path(), 16_000, 1)?;
    let start_ms = wal.manifest().started_at_ms;
    wal.write_system(&[0.5; 1_600])?;
    wal.checkpoint_capture(100, true)?;
    // Deliberately leave more than 100 ms between the checkpoint and finalization.
    std::thread::sleep(std::time::Duration::from_millis(125));
    wal.checkpoint_capture(200, true)?;
    // Audio drained after the last checkpoint still belongs in the WAL.
    wal.write_system(&[0.25; 160])?;

    let finalized = SessionState::read(wal.finalize()?)?;
    let actual = finalized
        .manifest
        .ended_at_ms
        .and_then(|end| end.checked_sub(start_ms));
    assert_eq!(
        actual,
        Some(100),
        "manifest duration must use the frozen capture clock"
    );
    assert_eq!(finalized.system_frames, 1_760);
    Ok(())
}
