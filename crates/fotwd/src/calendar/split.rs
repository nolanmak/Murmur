//! Create independent local sections without rewriting the original capture,
//! its notes, or its durable speech journals.

use std::path::{Path, PathBuf};

use fotw_pipeline::opus::{OpusOggWriter, OpusStreamReader};
use fotw_store::{Db, NewMeeting, NewRecording, NewSegment};

use super::{CaptureReview, review_key};

const RATE_HZ: u32 = 16_000;

pub(super) fn confirm(db: &mut Db, id: &str) -> Result<(), String> {
    let key = review_key(id);
    let decode = |raw: &str| serde_json::from_str::<CaptureReview>(raw).map_err(error);
    let snapshot = db
        .get_setting(&key)
        .map_err(error)?
        .ok_or("No split proposal.")?;
    let mut review = decode(&snapshot)?;
    if review.split_meetings.is_some() {
        return Ok(());
    }
    let boundary = review.split_ms.ok_or("No split proposal.")?;
    let choices = review.split_events.ok_or("No split events.")?;
    let meeting = db.meetings().get(id).map_err(error)?;
    let end = meeting.ended_at_ms.ok_or("Recording has no end time.")?;
    let start = meeting.started_at_ms;
    if start >= boundary || boundary >= end {
        return Err("Split falls outside the recording.".into());
    }
    let offset = u64::try_from(boundary.saturating_sub(start)).map_err(error)?;
    let epoch = db.meeting_input_epoch(id).map_err(error)?;
    let transcript = db.primary_transcript_id(id).map_err(error)?;
    let mut rows: [Vec<NewSegment>; 2] = Default::default();
    let mut transcript_origin = None;
    if let Some(transcript) = transcript {
        transcript_origin = Some(
            db.conn()
                .query_row(
                    "SELECT provider, model FROM transcripts WHERE id = ?1",
                    [&transcript],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .map_err(error)?,
        );
        for mut segment in crate::summarize::load_segments(db, id, &transcript).map_err(error)? {
            let side = usize::from(segment.start_ms >= offset);
            if side == 1 {
                segment.start_ms -= offset;
                segment.end_ms = segment.end_ms.saturating_sub(offset);
                for word in &mut segment.words {
                    word.start_ms = word.start_ms.saturating_sub(offset);
                    word.end_ms = word.end_ms.saturating_sub(offset);
                }
            } else if segment.end_ms > offset {
                // The source contains speech across the proposed gap.
                return Err("Transcript crosses the split point.".into());
            }
            let destination = &mut rows[side];
            destination.push(crate::persist::to_row(destination.len() as i64, &segment));
        }
    }
    let tracks = db.post_pass_tracks(id).map_err(error)?;
    if tracks.is_empty() && db.path().is_some() {
        let archived: bool = db
            .conn()
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM recordings WHERE meeting_id = ?1)",
                [id],
                |row| row.get(0),
            )
            .map_err(error)?;
        if !archived {
            return Err("Audio is still being archived. Try again when it is ready.".into());
        }
    }
    let (staged, tracks) = stage_audio(
        db.media_key(),
        db.path().and_then(Path::parent),
        &tracks,
        offset,
    )?;
    let created = db.update_setting(&key, |db, current| {
        if current.as_deref() != Some(&snapshot)
            && current
                .as_deref()
                .map(decode)
                .transpose()?
                .is_some_and(|review| review.split_meetings.is_some())
        {
            return Ok((None, false));
        }
        if current.as_deref() != Some(&snapshot)
            || db.meeting_input_epoch(id).map_err(error)? != epoch
        {
            return Err("The capture changed during the split. Try again.".into());
        }
        let delete_after_ms = db
            .conn()
            .query_row(
                "SELECT delete_after_ms FROM meetings WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .map_err(error)?;
        let mut ids = [String::new(), String::new()];
        for (side, (start, end)) in [(start, boundary), (boundary, end)].into_iter().enumerate() {
            let link = review
                .links
                .get(choices[side])
                .ok_or("No matching split event.")?
                .clone();
            let mut part = NewMeeting::new(&meeting.origin_device_id, &meeting.tz);
            part.title.clone_from(&link.title);
            part.started_at_ms = start;
            part.state = "ready".into();
            part.folder_id.clone_from(&meeting.folder_id);
            part.template_id.clone_from(&meeting.template_id);
            part.language.clone_from(&meeting.language);
            part.disclosed = meeting.disclosed;
            part.delete_after_ms = delete_after_ms;
            part.calendar_uid = Some(link.uid.clone());
            part.calendar_source = Some(link.source.clone());
            let transcript = transcript_origin.as_ref().map(|(provider, model)| {
                (provider.as_str(), model.as_str(), rows[side].as_slice())
            });
            let id = db
                .insert_capture_part(part, end, transcript, &tracks[side])
                .map_err(error)?;
            crate::invitees::replace_names(db, &id, &link.invitees)?;
            let child = CaptureReview {
                links: review.links.clone(),
                starts_ms: review.starts_ms.clone(),
                selected: Some(choices[side]),
                derived: true,
                ..CaptureReview::default()
            };
            db.put_setting_in_transaction(
                &review_key(&id),
                &serde_json::to_string(&child).map_err(error)?,
            )
            .map_err(error)?;
            ids[side] = id;
        }
        review.split_meetings = Some(ids);
        Ok((Some(serde_json::to_string(&review).map_err(error)?), true))
    });
    if matches!(created, Ok(true))
        && let Some(staged) = staged
    {
        let _ = staged.keep();
    }
    created.map(|_| ())
}

fn stage_audio(
    key: &fotw_media::MediaKey,
    root: Option<&Path>,
    tracks: &[(String, String)],
    offset_ms: u64,
) -> Result<(Option<tempfile::TempDir>, [Vec<NewRecording>; 2]), String> {
    let mut output: [Vec<NewRecording>; 2] = Default::default();
    if tracks.is_empty() {
        return Ok((None, output));
    }
    let root = root.ok_or("Audio has no library path.")?;
    let media = root.join("media");
    std::fs::create_dir_all(&media).map_err(error)?;
    let staged = tempfile::Builder::new()
        .prefix("capture-split-")
        .tempdir_in(media)
        .map_err(error)?;
    let cut = offset_ms.saturating_mul(u64::from(RATE_HZ / 1_000));
    for (channel, relative) in tracks {
        if !matches!(channel.as_str(), "mic" | "system")
            || !Path::new(relative)
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
        {
            return Err("Invalid saved audio track.".into());
        }
        let mut reader =
            OpusStreamReader::from_archive(key.open(&root.join(relative)).map_err(error)?, RATE_HZ)
                .map_err(error)?;
        let paths = [0, 1].map(|side| staged.path().join(format!("{side}-{channel}.opus.age")));
        let create = |path: &Path| key.encrypt(std::fs::File::create_new(path)?);
        let mut sinks = [
            create(&paths[0]).map_err(error)?,
            create(&paths[1]).map_err(error)?,
        ];
        let [left, right] = &mut sinks;
        let mut writers = [
            OpusOggWriter::new(left, RATE_HZ).map_err(error)?,
            OpusOggWriter::new(right, RATE_HZ).map_err(error)?,
        ];
        let mut samples = Vec::new();
        let mut position = 0u64;
        loop {
            let count = reader
                .read_into(&mut samples, RATE_HZ as usize)
                .map_err(error)?;
            if count == 0 {
                break;
            }
            let middle = cut.saturating_sub(position).min(count as u64) as usize;
            writers[0].push_f32(&samples[..middle]).map_err(error)?;
            writers[1].push_f32(&samples[middle..]).map_err(error)?;
            position += count as u64;
            samples.clear();
        }
        let [left, right] = writers;
        let stats = [
            left.finish().map_err(error)?,
            right.finish().map_err(error)?,
        ];
        for (index, (sink, path)) in sinks.into_iter().zip(paths).enumerate() {
            let file = sink.finish().map_err(error)?;
            file.sync_all().map_err(error)?;
            let rel_path: PathBuf = path.strip_prefix(root).map_err(error)?.into();
            output[index].push(NewRecording {
                encrypted: true,
                channel: channel.clone(),
                rel_path: rel_path
                    .to_str()
                    .ok_or("Invalid split audio path.")?
                    .to_owned(),
                bytes: file.metadata().map_err(error)?.len(),
                duration_ms: stats[index].duration_ms(),
                sample_rate_hz: RATE_HZ,
            });
        }
    }
    std::fs::File::open(staged.path())
        .and_then(|file| file.sync_all())
        .map_err(error)?;
    Ok((Some(staged), output))
}

fn error(error: impl std::fmt::Display) -> String {
    error.to_string()
}

type Gaps = Vec<(i64, i64)>;

/// Only inspect up to 91 seconds on either side of each candidate boundary.
pub(crate) fn capture_gaps(
    dir: &Path,
    started: i64,
    ended: i64,
    events: &[super::ScheduledEvent],
) -> (Gaps, Gaps) {
    let Ok(session) = fotw_pipeline::wal::SessionState::read(dir) else {
        return (Vec::new(), Vec::new());
    };
    if session.mic_frames == 0 || session.system_frames == 0 {
        return (Vec::new(), Vec::new());
    }
    let formats = session.manifest.track_formats(dir);
    let mut mic = Vec::new();
    let mut system = Vec::new();
    let mut previous_boundary = None;
    for event in events
        .iter()
        .filter(|e| started < e.start_ms && e.start_ms < ended)
    {
        if previous_boundary == Some(event.start_ms) {
            continue;
        }
        previous_boundary = Some(event.start_ms);
        let start = event.start_ms.saturating_sub(91_000).max(started);
        let end = event.start_ms.saturating_add(91_000).min(ended);
        for (name, format, gaps) in [
            ("mic.pcm", formats.mic, &mut mic),
            ("system.pcm", formats.system, &mut system),
        ] {
            gaps.extend(
                silent_intervals(&dir.join(name), format, started, start, end).unwrap_or_default(),
            );
        }
    }
    // Preserve gaps the capture layer observed even if it had no frames for
    // the whole gap or the padding is shorter than the capture clock.
    for gap in session.manifest.gaps {
        let (Ok(start), Ok(end)) = (i64::try_from(gap.start_ms), i64::try_from(gap.end_ms)) else {
            continue;
        };
        let target = if gap.reason.starts_with("mic: ") {
            &mut mic
        } else if gap.reason.starts_with("system: ") {
            &mut system
        } else {
            continue;
        };
        target.push((started.saturating_add(start), started.saturating_add(end)));
    }
    (merge_gaps(mic), merge_gaps(system))
}

fn merge_gaps(mut gaps: Gaps) -> Gaps {
    gaps.sort_unstable();
    let mut merged: Gaps = Vec::new();
    for (start, end) in gaps {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

/// Find quiet 100 ms blocks using the full interleaved PCM. A missing or
/// incomplete block provides no silence evidence.
fn silent_intervals(
    path: &Path,
    format: fotw_pipeline::wal::TrackFormat,
    epoch: i64,
    start: i64,
    end: i64,
) -> std::io::Result<Gaps> {
    use std::io::{ErrorKind, Read, Seek, SeekFrom};

    let bytes_per_frame = u64::from(format.channels) * 2;
    let frames_at = |time: i64| time.abs_diff(epoch) * u64::from(format.sample_rate_hz) / 1_000;
    let mut reader = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut pcm = Vec::new();
    let mut gaps = Vec::new();
    let mut quiet_start = None;
    let mut time = start;
    reader.seek(SeekFrom::Start(frames_at(start) * bytes_per_frame))?;
    while time.saturating_add(100) <= end {
        let next = time + 100;
        let bytes = (frames_at(next) - frames_at(time)) * bytes_per_frame;
        pcm.resize(bytes as usize, 0);
        match reader.read_exact(&mut pcm) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
        // A peak below -60 dBFS excludes ordinary microphone noise without
        // treating a speech pause on only one source as a shared silence.
        if pcm
            .chunks_exact(2)
            .all(|sample| i16::from_le_bytes([sample[0], sample[1]]).unsigned_abs() <= 32)
        {
            quiet_start.get_or_insert(time);
        } else if let Some(begin) = quiet_start.take() {
            gaps.push((begin, time));
        }
        time = next;
    }
    if let Some(begin) = quiet_start {
        gaps.push((begin, time));
    }
    Ok(gaps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_audio_split_rebases_both_channels() {
        let root = tempfile::tempdir().unwrap();
        let mut tracks = Vec::new();
        for channel in ["system", "mic"] {
            let relative = format!("{channel}.ogg");
            let mut writer = OpusOggWriter::create(root.path().join(&relative), RATE_HZ).unwrap();
            writer.push_i16(&vec![0; 2 * RATE_HZ as usize]).unwrap();
            writer.finish().unwrap();
            tracks.push((channel.to_owned(), relative));
        }
        let key = fotw_media::MediaKey::derive(&[42; 32]);
        let (_staged, clips) = stage_audio(&key, Some(root.path()), &tracks, 750).unwrap();
        for (clip, duration) in clips.iter().zip([750, 1_250]) {
            assert_eq!(clip.len(), 2);
            for track in clip {
                assert!(track.encrypted);
                let decoded = fotw_pipeline::opus::decode_ogg_opus(
                    key.open(&root.path().join(&track.rel_path)).unwrap(),
                    RATE_HZ,
                )
                .unwrap();
                assert_eq!(decoded.duration_ms(), duration);
            }
        }
    }

    #[test]
    fn silence_requires_complete_quiet_pcm_blocks() {
        let root = tempfile::tempdir().unwrap();
        let track = root.path().join("mic.pcm");
        let mut samples = vec![0u8; 610];
        samples[200..202].copy_from_slice(&i16::MAX.to_le_bytes());
        std::fs::write(&track, samples).unwrap();
        let format = fotw_pipeline::wal::TrackFormat::new(1_000, 1);
        assert_eq!(
            silent_intervals(&track, format, 0, 0, 1_000).unwrap(),
            [(0, 100), (200, 300)]
        );
    }
}
