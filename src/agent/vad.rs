//! Energy-based end-of-turn detection for 16 kHz mono microphone audio.

const FRAME: usize = 320; // 20 ms
const ONSET: usize = 6; // 120 ms
const SILENCE: usize = 38; // 760 ms
const IDLE: usize = 1500; // 30 s

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Listen,
    Finish,
    NoSpeech,
}

#[derive(Default)]
pub(crate) struct Vad {
    energy: f32,
    samples: usize,
    frames: usize,
    voiced: usize,
    quiet: usize,
    speaking: bool,
}

impl Vad {
    pub(crate) fn observe(&mut self, samples: &[f32]) -> Decision {
        for &sample in samples {
            self.energy += sample * sample;
            self.samples += 1;
            if self.samples < FRAME {
                continue;
            }
            let voiced = self.energy / FRAME as f32 >= 0.01_f32.powi(2);
            self.energy = 0.0;
            self.samples = 0;
            self.frames += 1;
            self.voiced = if voiced { self.voiced + 1 } else { 0 };
            self.speaking |= self.voiced >= ONSET;
            self.quiet = if voiced { 0 } else { self.quiet + 1 };
            if self.speaking && self.quiet >= SILENCE {
                return Decision::Finish;
            }
            if !self.speaking && self.frames >= IDLE && self.voiced == 0 {
                return Decision::NoSpeech;
            }
        }
        Decision::Listen
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_silence_and_short_noise_do_not_end_a_turn() {
        let mut vad = Vad::default();
        assert_eq!(vad.observe(&[0.5; FRAME * (ONSET - 1)]), Decision::Listen);
        assert_eq!(
            vad.observe(&vec![0.0; FRAME * (IDLE - ONSET)]),
            Decision::Listen
        );
        assert_eq!(vad.observe(&[0.0; FRAME]), Decision::NoSpeech);
    }

    #[test]
    fn detects_an_utterance_across_arbitrary_capture_drains() {
        let mut vad = Vad::default();
        assert_eq!(vad.observe(&[0.03; FRAME * ONSET - 1]), Decision::Listen);
        assert_eq!(vad.observe(&[0.03]), Decision::Listen);
        assert_eq!(vad.observe(&[0.0; FRAME * (SILENCE - 1)]), Decision::Listen);
        assert_eq!(vad.observe(&[0.03; FRAME]), Decision::Listen);
        assert_eq!(vad.observe(&[0.0; FRAME * SILENCE]), Decision::Finish);
    }
}
