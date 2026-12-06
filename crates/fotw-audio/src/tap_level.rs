//! Measured level correction for system process taps.

// Linear full-scale units. Ignore very quiet chunks when estimating gain so
// pauses don't wind it up. Even an active chunk can receive at most +24 dB.
const TARGET_RMS: f64 = 0.125;
const ACTIVE_RMS: f64 = 0.001;
const MAX_GAIN: f64 = 16.0;
const TIME_CONSTANT_SECONDS: f64 = 2.0;

/// Per-tap RMS automatic gain control. Create a fresh instance on each tap start.
#[derive(Default)]
pub struct TapLevel {
    active_power: Option<f64>,
    gain: f64,
    input_energy: f64,
    input_samples: u64,
}

impl TapLevel {
    /// Measure the uncorrected input and write level-corrected interleaved PCM.
    ///
    /// Supply equal-length buffers of complete frames and their duration in
    /// seconds. The caller owns the output storage so this can run in the IOProc.
    pub fn process(&mut self, input: &[f32], output: &mut [f32], seconds: f64, channels: usize) {
        if input.is_empty() {
            return;
        }
        let mut energy = 0.0;
        let mut peak = 0.0_f64;
        for &sample in input {
            if sample.is_finite() {
                let sample = f64::from(sample);
                energy += sample * sample;
                peak = peak.max(sample.abs());
            }
        }
        self.input_energy += energy;
        self.input_samples += input.len() as u64;
        let power = energy / input.len() as f64;
        let first_active = self.active_power.is_none();
        if power >= ACTIVE_RMS * ACTIVE_RMS {
            let weight = seconds / (TIME_CONSTANT_SECONDS + seconds);
            self.active_power = Some(
                self.active_power
                    .map_or(power, |previous| previous + weight * (power - previous)),
            );
        }
        let desired = self
            .active_power
            .map_or(1.0, |power| (TARGET_RMS / power.sqrt()).min(MAX_GAIN));
        // A shared peak ceiling keeps PCM in range without clipping one
        // channel independently. Peak protection can engage immediately.
        let end = desired.min(1.0 / peak);
        let start = if first_active {
            end
        } else {
            self.gain.min(1.0 / peak)
        };
        let frames = input.len() / channels;
        let step = (end - start) / frames as f64;
        for (index, (src, dst)) in input
            .chunks_exact(channels)
            .zip(output.chunks_exact_mut(channels))
            .enumerate()
        {
            let gain = start + step * (index + 1) as f64;
            for (&sample, corrected) in src.iter().zip(dst) {
                *corrected = if sample.is_finite() {
                    (f64::from(sample) * gain) as f32
                } else {
                    0.0
                };
            }
        }
        self.gain = end;
    }

    /// Sample-weighted RMS of the uncorrected input, including silence.
    pub fn input_rms(&self) -> Option<f64> {
        (self.input_samples != 0).then(|| (self.input_energy / self.input_samples as f64).sqrt())
    }
}

#[cfg(test)]
mod tests {
    use super::TapLevel;

    #[test]
    fn reported_four_pair_attenuation_is_removed_across_chunks() {
        let mut speakers = TapLevel::default();
        let mut interface = TapLevel::default();
        for amplitude in [0.20, 0.08, 0.32, 0.0, 0.16].into_iter().cycle().take(100) {
            let input = [amplitude, -amplitude].repeat(480);
            let quieter: Vec<_> = input.iter().map(|sample| sample * 0.25).collect();
            let mut a = [0.0; 960];
            let mut b = [0.0; 960];
            speakers.process(&input, &mut a, 0.01, 2);
            interface.process(&quieter, &mut b, 0.01, 2);
            assert!(a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-6));
        }
        assert!(
            (speakers.input_rms().unwrap() / interface.input_rms().unwrap() - 4.0).abs() < 1e-6
        );
    }

    #[test]
    fn silence_and_quiet_noise_do_not_set_the_initial_gain() {
        let mut level = TapLevel::default();
        assert_eq!(level.input_rms(), None);
        let mut output = [1.0; 2];
        level.process(&[0.0; 2], &mut output, 0.01, 2);
        assert_eq!(output, [0.0; 2]);
        assert_eq!(level.input_rms(), Some(0.0));
        level.process(&[0.0001; 2], &mut output, 0.01, 2);
        assert_eq!(output, [0.0001; 2]);
        level.process(&[0.025; 2], &mut output, 0.01, 2);
        assert!((output[0] - 0.125).abs() < 1e-6);
    }

    #[test]
    fn sudden_peaks_are_safe_and_stereo_shares_one_gain() {
        let mut level = TapLevel::default();
        let mut output = [0.0; 4];
        level.process(&[0.01; 4], &mut output, 0.01, 2);
        assert!(output[0] > 0.1);
        level.process(&[1.0, -0.5, 0.5, -0.25], &mut output, 0.01, 2);
        assert!(output.iter().all(|sample| sample.abs() <= 1.0));
        assert_eq!(output[0], -2.0 * output[1]);
        assert_eq!(output[2], -2.0 * output[3]);
        level.process(&[f32::NAN, f32::INFINITY, 0.0, 0.0], &mut output, 0.01, 2);
        assert_eq!(output, [0.0; 4]);
        assert!(level.input_rms().unwrap().is_finite());
    }
}
