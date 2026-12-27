//! On-device music classification using the macOS Sound Analysis model.

use std::ffi::c_void;
use std::ops::Range;
use std::ptr::NonNull;

use crate::{SttError, SttErrorClass, vad::MusicClassifier};

unsafe extern "C" {
    fn fotw_music_create() -> *mut c_void;
    fn fotw_music_destroy(handle: *mut c_void);
    fn fotw_music_analyze(
        handle: *mut c_void,
        pcm: *const f32,
        count: u32,
        region: extern "C" fn(*mut c_void, usize, usize),
        context: *mut c_void,
    ) -> bool;
}

/// One request per leg, with an independent analyzer timeline for each chunk.
struct SoundAnalysis(NonNull<c_void>);

// SAFETY: The request is owned by this instance, accessed serially, and the
// bridge unregisters the observer before returning from each analysis.
unsafe impl Send for SoundAnalysis {}

/// Whether the experimental music gate was enabled for corpus evaluation.
#[must_use]
pub fn evaluation_enabled() -> bool {
    std::env::var("FOTW_MUSIC_GATE").as_deref() == Ok("1")
}

/// Create the built-in Sound Analysis classifier without fetching model files.
///
/// # Errors
///
/// If the platform classifier or its required labels are unavailable.
pub fn sound_analysis_classifier() -> Result<Box<dyn MusicClassifier>, SttError> {
    // SAFETY: Takes no arguments and returns an owned handle or null.
    let handle = unsafe { fotw_music_create() };
    let handle = NonNull::new(handle).ok_or_else(|| {
        SttError::new(
            SttErrorClass::Unsupported,
            "sound-analysis",
            "the macOS music classifier is unavailable",
        )
    })?;
    Ok(Box::new(SoundAnalysis(handle)))
}

impl Drop for SoundAnalysis {
    fn drop(&mut self) {
        // SAFETY: One release for the owned handle returned by create.
        unsafe { fotw_music_destroy(self.0.as_ptr()) };
    }
}

impl MusicClassifier for SoundAnalysis {
    fn music_only(&mut self, pcm: &[f32]) -> Result<Vec<Range<usize>>, SttError> {
        extern "C" fn collect(context: *mut c_void, start: usize, end: usize) {
            // SAFETY: The bridge calls this synchronously with the vector
            // pointer passed below, after the analyzer has finished.
            unsafe { &mut *context.cast::<Vec<Range<usize>>>() }.push(start..end);
        }

        let error = || {
            SttError::new(
                SttErrorClass::Server,
                "sound-analysis",
                "could not classify music in the local audio chunk",
            )
        };
        let mut ranges = Vec::<Range<usize>>::new();
        if pcm.is_empty() {
            return Ok(ranges);
        }
        let count = u32::try_from(pcm.len()).map_err(|_| error())?;
        // SAFETY: PCM and the result vector live through the synchronous call.
        // The bridge copies the PCM and does not retain the vector pointer.
        let ok = unsafe {
            fotw_music_analyze(
                self.0.as_ptr(),
                pcm.as_ptr(),
                count,
                collect,
                (&raw mut ranges).cast(),
            )
        };
        if !ok {
            return Err(error());
        }
        Ok(ranges)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The classifier judges whole windows, and what is left over with audio
    /// from before it. Whatever it hears, its answer must stay inside the
    /// chunk it was given.
    #[test]
    fn every_chunk_length_is_answered_inside_the_chunk() {
        // Some virtual machines have no Sound Analysis model.
        let Ok(mut classifier) = sound_analysis_classifier() else {
            return;
        };
        let window = 3 * 16_000;
        for length in [
            0,
            1,
            1_600,
            window - 1,
            window,
            window + 1,
            2 * window + 9_000,
        ] {
            let pcm: Vec<f32> = (0..length)
                .map(|n| {
                    let t = n as f32 / 16_000.0;
                    [220.0, 277.2, 329.6]
                        .iter()
                        .map(|hz| 0.1 * (t * hz * std::f32::consts::TAU).sin())
                        .sum()
                })
                .collect();
            for range in classifier.music_only(&pcm).unwrap() {
                assert!(
                    range.start < range.end && range.end <= length,
                    "{range:?} of {length}"
                );
            }
        }
    }
}
