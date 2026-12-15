//! EXPERIMENTAL, UNQUALIFIED LocalVQE echo cancellation (opt-in `localvqe` feature).
//!
//! Nothing here downloads anything. The caller supplies a trusted native
//! runtime and a model file; the model's exact byte count and SHA256 must match
//! a pinned public file before any native code is loaded.

use std::path::Path;

/// LocalVQE's fixed sample rate.
pub const RATE_HZ: u32 = 16_000;
/// LocalVQE's fixed streaming hop, in mono samples.
pub const HOP_SAMPLES: usize = 256;

/// One pinned public model file.
#[derive(Debug, PartialEq, Eq)]
pub struct PinnedModel {
    /// Stable identifier, also used as the processing profile.
    pub name: &'static str,
    /// Exact file length in bytes.
    pub bytes: u64,
    /// Lower-case hex SHA256 of the whole file.
    pub sha256: &'static str,
    /// The model also denoises/dereverberates near-end audio.
    pub joint_noise_reduction: bool,
}

/// v1.4 echo-only model: the only file the app backend admits.
pub const V1_4_AEC: PinnedModel = PinnedModel {
    name: "localvqe-v1.4-aec-200K-f32",
    bytes: 2_924_224,
    sha256: "b6e43138588a83bfe903ab5e143b4020b91c1e1629f5a575ac5855ff0003c731",
    joint_noise_reduction: false,
};
/// v1.2 joint model: evaluation only; it lost near-end words in #207.
pub const V1_2: PinnedModel = PinnedModel {
    name: "localvqe-v1.2-1.3M-f32",
    bytes: 5_173_088,
    sha256: "4856ecf5f522b23fb2bc5caeac81f323c0ef1c4c156a9c7d40a6adbe092ba9ce",
    joint_noise_reduction: true,
};

/// Refusals happen before native code runs wherever possible.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The model file could not be read.
    #[error("LocalVQE model could not be read: {0}")]
    Io(#[from] std::io::Error),
    /// The file length matches no allowed pinned model.
    #[error("unapproved LocalVQE model size")]
    Size,
    /// The file changed while it was being verified or loaded.
    #[error("LocalVQE model changed during verification")]
    Changed,
    /// The digest matches no allowed pinned model.
    #[error("unapproved LocalVQE model checksum")]
    Checksum,
    /// The native runtime refused a call or produced invalid output.
    #[error("LocalVQE runtime: {0}")]
    Runtime(String),
    /// Input PCM has the wrong shape or invalid samples.
    #[error("invalid LocalVQE PCM shape/range")]
    Pcm,
    /// Capture arrived without its paired render reference.
    #[error("LocalVQE capture has no paired render reference")]
    MissingReference,
}

/// Verify `path` against `allowed` without loading native code.
///
/// # Errors
/// Unreadable, wrong-length or wrong-digest files.
pub fn verify(
    path: &Path,
    allowed: &[&'static PinnedModel],
) -> Result<&'static PinnedModel, Error> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    if !allowed.iter().any(|m| m.bytes == size) {
        return Err(Error::Size);
    }
    let mut hash = Sha256::new();
    let mut read = 0_u64;
    let mut buffer = vec![0_u8; 64 * 1024];
    // Read one byte past the pinned length so growth during hashing is caught.
    let mut limited = file.take(size + 1);
    loop {
        let n = limited.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        read += n as u64;
        hash.update(&buffer[..n]);
    }
    if read != size {
        return Err(Error::Changed);
    }
    let digest = hash.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    allowed
        .iter()
        .copied()
        .find(|m| m.bytes == size && m.sha256 == hex)
        .ok_or(Error::Checksum)
}

/// Validate a pair of PCM buffers before any native call.
///
/// # Errors
/// [`Error::Pcm`] for unequal lengths, fewer than `min` samples, or samples
/// outside [-1, 1] / non-finite.
pub fn validate_pcm(mic: &[f32], reference: &[f32], min: usize) -> Result<(), Error> {
    if mic.len() < min
        || mic.len() != reference.len()
        || mic
            .iter()
            .chain(reference)
            .any(|x| !x.is_finite() || x.abs() > 1.0)
    {
        return Err(Error::Pcm);
    }
    Ok(())
}

/// One streaming hop of a loaded model.
pub trait HopProcessor {
    /// Process exactly one hop; `out` must be fully written.
    ///
    /// # Errors
    /// Runtime refusal.
    fn process_hop(&mut self, mic: &[f32], reference: &[f32], out: &mut [f32])
    -> Result<(), Error>;
    /// Clear all streaming history.
    fn reset(&mut self);
}

/// [`crate::aec::Backend`] adapter for a streaming LocalVQE runtime.
///
/// The adapter always analyzes a render frame before its paired capture; that
/// frame is held here and consumed by exactly one capture call.
pub struct StreamingBackend<P: HopProcessor> {
    processor: P,
    reference: [f32; HOP_SAMPLES],
    has_reference: bool,
}

impl<P: HopProcessor> StreamingBackend<P> {
    /// Measured output delay of the pinned streaming hop API, in samples: the
    /// 512-point overlap-add publishes each hop one hop after its input.
    pub const DELAY_SAMPLES: usize = HOP_SAMPLES;
    /// Wrap a loaded processor.
    pub fn new(processor: P) -> Self {
        Self {
            processor,
            reference: [0.0; HOP_SAMPLES],
            has_reference: false,
        }
    }
}

impl<P: HopProcessor> crate::aec::Backend for StreamingBackend<P> {
    type Error = Error;
    fn frame_samples(&self) -> usize {
        HOP_SAMPLES
    }
    fn delay_samples(&self) -> usize {
        Self::DELAY_SAMPLES
    }
    fn analyze_render(&mut self, frame: &[f32]) -> Result<(), Error> {
        if frame.len() != HOP_SAMPLES {
            return Err(Error::Pcm);
        }
        validate_pcm(frame, frame, HOP_SAMPLES)?;
        self.reference.copy_from_slice(frame);
        self.has_reference = true;
        Ok(())
    }
    fn process_capture(&mut self, frame: &[f32], output: &mut [f32]) -> Result<(), Error> {
        if frame.len() != HOP_SAMPLES || output.len() != HOP_SAMPLES {
            return Err(Error::Pcm);
        }
        if !self.has_reference {
            return Err(Error::MissingReference);
        }
        validate_pcm(frame, &self.reference, HOP_SAMPLES)?;
        self.has_reference = false;
        output.fill(f32::NAN);
        self.processor.process_hop(frame, &self.reference, output)?;
        if output.iter().any(|x| !x.is_finite()) {
            return Err(Error::Runtime("non-finite output".into()));
        }
        Ok(())
    }
    fn reset(&mut self) -> Result<(), Error> {
        self.has_reference = false;
        self.processor.reset();
        Ok(())
    }
}

pub use native::Runtime;

mod native {
    use super::{Error, HOP_SAMPLES, HopProcessor, PinnedModel, RATE_HZ, validate_pcm, verify};
    use libloading::Library;
    use std::{
        ffi::{CString, c_char, c_int},
        path::Path,
    };

    type NewOptions = unsafe extern "C" fn() -> usize;
    type FreeOptions = unsafe extern "C" fn(usize);
    type SetString = unsafe extern "C" fn(usize, *const c_char) -> c_int;
    type SetThreads = unsafe extern "C" fn(usize, c_int) -> c_int;
    type NewContext = unsafe extern "C" fn(usize) -> usize;
    type FreeContext = unsafe extern "C" fn(usize);
    type GetInt = unsafe extern "C" fn(usize) -> c_int;
    type Process = unsafe extern "C" fn(usize, *const f32, *const f32, c_int, *mut f32) -> c_int;
    type Reset = unsafe extern "C" fn(usize);
    type NoiseGate = unsafe extern "C" fn(usize, c_int, f32) -> c_int;

    /// A loaded LocalVQE context, pinned to the C ABI of LocalVQE revision
    /// `7f61cd05095d42e56a135b303f5bb4d761da22b9` (`localvqe_api.h`), CPU only,
    /// with its optional hard noise gate explicitly disabled.
    pub struct Runtime {
        context: usize,
        model: &'static PinnedModel,
        batch: Process,
        hop: Process,
        reset: Reset,
        free: FreeContext,
        // Dropped after `Drop::drop` frees the context.
        _library: Library,
    }

    impl Runtime {
        /// Verify the model against `allowed`, then load `library` and the model.
        /// The model is verified again after native loading, so a file swapped
        /// during initialization is refused.
        ///
        /// # Errors
        /// Any verification refusal (before native code is loaded), a missing
        /// symbol, initialization failure or unexpected runtime shape.
        pub fn load(
            library: &Path,
            model_path: &Path,
            allowed: &[&'static PinnedModel],
            threads: u8,
        ) -> Result<Self, Error> {
            let model = verify(model_path, allowed)?;
            let runtime = |e: &dyn std::fmt::Display| Error::Runtime(e.to_string());
            let path = CString::new(
                model_path
                    .to_str()
                    .ok_or_else(|| Error::Runtime("model path must be UTF-8".into()))?,
            )
            .map_err(|e| runtime(&e))?;
            // SAFETY: the caller explicitly supplies a trusted runtime built
            // from the pinned revision. Loading runs its initializers.
            let library = unsafe { Library::new(library) }.map_err(|e| runtime(&e))?;
            macro_rules! symbol {
                ($name:literal, $ty:ty) => {
                    // SAFETY: the signature matches the pinned header; the
                    // copied fn pointer is only used while `library` lives.
                    unsafe {
                        *library
                            .get::<$ty>(concat!($name, "\0").as_bytes())
                            .map_err(|e| runtime(&e))?
                    }
                };
            }
            let new_options = symbol!("localvqe_options_new", NewOptions);
            let free_options = symbol!("localvqe_options_free", FreeOptions);
            let set_path = symbol!("localvqe_options_set_model_path", SetString);
            let set_backend = symbol!("localvqe_options_set_backend", SetString);
            let set_threads = symbol!("localvqe_options_set_threads", SetThreads);
            let new_context = symbol!("localvqe_new_with_options", NewContext);
            let free = symbol!("localvqe_free", FreeContext);
            let batch = symbol!("localvqe_process_f32", Process);
            let hop = symbol!("localvqe_process_frame_f32", Process);
            let reset = symbol!("localvqe_reset", Reset);
            let sample_rate = symbol!("localvqe_sample_rate", GetInt);
            let hop_length = symbol!("localvqe_hop_length", GetInt);
            let noise_gate = symbol!("localvqe_set_noise_gate", NoiseGate);
            // SAFETY: the options handle lives across these calls; setters copy
            // the strings, and `path` outlives them.
            let context = unsafe {
                let options = new_options();
                if options == 0 {
                    return Err(Error::Runtime("options allocation failed".into()));
                }
                let configured = set_path(options, path.as_ptr()) == 0
                    && set_backend(options, c"CPU".as_ptr()) == 0
                    && set_threads(options, c_int::from(threads.clamp(1, 4))) == 0;
                let context = if configured { new_context(options) } else { 0 };
                free_options(options);
                context
            };
            if context == 0 {
                return Err(Error::Runtime("model initialization failed".into()));
            }
            let runtime = Self {
                context,
                model,
                batch,
                hop,
                reset,
                free,
                _library: library,
            };
            // SAFETY: `runtime` owns a live context; refusal drops it.
            let shape_ok = unsafe {
                sample_rate(context) == RATE_HZ as c_int
                    && hop_length(context) == HOP_SAMPLES as c_int
                    && noise_gate(context, 0, -90.0) == 0
            };
            if !shape_ok {
                return Err(Error::Runtime(
                    "unexpected runtime shape or noise-gate refusal".into(),
                ));
            }
            if verify(model_path, &[model])? != model {
                return Err(Error::Changed);
            }
            Ok(runtime)
        }

        /// The verified pinned model.
        pub fn model(&self) -> &'static PinnedModel {
            self.model
        }

        /// Whole-clip processing (evaluation): output is sample-aligned.
        ///
        /// # Errors
        /// Invalid PCM, runtime refusal or non-finite output.
        pub fn process_batch(&mut self, mic: &[f32], reference: &[f32]) -> Result<Vec<f32>, Error> {
            validate_pcm(mic, reference, 512)?;
            let count = c_int::try_from(mic.len()).map_err(|_| Error::Pcm)?;
            let mut out = vec![f32::NAN; mic.len()];
            // SAFETY: three distinct buffers of `count` samples; out writable.
            let code = unsafe {
                (self.batch)(
                    self.context,
                    mic.as_ptr(),
                    reference.as_ptr(),
                    count,
                    out.as_mut_ptr(),
                )
            };
            if code != 0 || out.iter().any(|x| !x.is_finite()) {
                return Err(Error::Runtime("batch refused or non-finite output".into()));
            }
            Ok(out)
        }
    }

    impl HopProcessor for Runtime {
        fn process_hop(
            &mut self,
            mic: &[f32],
            reference: &[f32],
            out: &mut [f32],
        ) -> Result<(), Error> {
            if mic.len() != HOP_SAMPLES
                || reference.len() != HOP_SAMPLES
                || out.len() != HOP_SAMPLES
            {
                return Err(Error::Pcm);
            }
            // SAFETY: three distinct one-hop buffers; out writable; live context.
            let code = unsafe {
                (self.hop)(
                    self.context,
                    mic.as_ptr(),
                    reference.as_ptr(),
                    HOP_SAMPLES as c_int,
                    out.as_mut_ptr(),
                )
            };
            if code != 0 {
                return Err(Error::Runtime(format!("hop refused ({code})")));
            }
            Ok(())
        }
        fn reset(&mut self) {
            // SAFETY: live context.
            unsafe { (self.reset)(self.context) }
        }
    }

    impl Drop for Runtime {
        fn drop(&mut self) {
            // SAFETY: exactly one owned context; the library outlives this call.
            unsafe { (self.free)(self.context) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aec::Backend;

    fn temp(name: &str, bytes: &[u8]) -> tempfile::TempPath {
        let file = tempfile::Builder::new().prefix(name).tempfile().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        file.into_temp_path()
    }

    #[test]
    fn the_loaded_backend_can_move_onto_the_processing_worker() {
        fn send<T: Send + 'static>() {}
        send::<StreamingBackend<Runtime>>();
    }

    #[test]
    fn pins_are_the_authorized_public_files() {
        assert_eq!(V1_4_AEC.bytes, 2_924_224);
        assert_eq!(
            V1_4_AEC.sha256,
            "b6e43138588a83bfe903ab5e143b4020b91c1e1629f5a575ac5855ff0003c731"
        );
        assert_eq!(V1_2.bytes, 5_173_088);
        assert_eq!(
            V1_2.sha256,
            "4856ecf5f522b23fb2bc5caeac81f323c0ef1c4c156a9c7d40a6adbe092ba9ce"
        );
    }

    #[test]
    fn wrong_length_is_refused_before_hashing() {
        let path = temp("fotw-localvqe-empty", &[]);
        assert!(matches!(verify(&path, &[&V1_4_AEC]), Err(Error::Size)));
    }

    #[test]
    fn correct_length_does_not_admit_unknown_weights() {
        let path = temp("fotw-localvqe-zeros", &vec![0; 2_924_224]);
        assert!(matches!(verify(&path, &[&V1_4_AEC]), Err(Error::Checksum)));
    }

    #[test]
    fn a_pinned_model_outside_the_allowlist_is_refused_by_size() {
        // v1.2's length is not admitted when only v1.4 is allowed.
        let path = temp("fotw-localvqe-v12-len", &vec![0; 5_173_088]);
        assert!(matches!(verify(&path, &[&V1_4_AEC]), Err(Error::Size)));
    }

    #[test]
    fn missing_model_is_an_io_refusal() {
        let path =
            std::env::temp_dir().join(format!("fotw-localvqe-absent-{}", std::process::id()));
        assert!(matches!(verify(&path, &[&V1_4_AEC]), Err(Error::Io(_))));
    }

    #[test]
    fn malformed_pcm_is_refused_before_a_native_call() {
        let valid = vec![0.0; 512];
        assert!(validate_pcm(&valid, &valid, 512).is_ok());
        assert!(validate_pcm(&valid[..511], &valid[..511], 512).is_err());
        assert!(validate_pcm(&valid, &valid[..511], 1).is_err());
        for sample in [f32::NAN, f32::INFINITY, 1.01, -1.01] {
            let mut invalid = valid.clone();
            invalid[300] = sample;
            assert!(validate_pcm(&invalid, &valid, 512).is_err());
            assert!(validate_pcm(&valid, &invalid, 512).is_err());
        }
    }

    /// Records calls; output is mic minus reference, one hop late.
    #[derive(Default)]
    struct Fake {
        calls: Vec<(Vec<f32>, Vec<f32>)>,
        resets: usize,
        fail: bool,
    }
    impl HopProcessor for Fake {
        fn process_hop(
            &mut self,
            mic: &[f32],
            reference: &[f32],
            out: &mut [f32],
        ) -> Result<(), Error> {
            if self.fail {
                return Err(Error::Runtime("refused".into()));
            }
            self.calls.push((mic.to_vec(), reference.to_vec()));
            for ((o, m), r) in out.iter_mut().zip(mic).zip(reference) {
                *o = m - r;
            }
            Ok(())
        }
        fn reset(&mut self) {
            self.resets += 1;
        }
    }

    #[test]
    fn backend_shape_is_one_hop_with_its_measured_delay() {
        let backend = StreamingBackend::new(Fake::default());
        assert_eq!(backend.frame_samples(), HOP_SAMPLES);
        assert_eq!(backend.delay_samples(), HOP_SAMPLES);
    }

    #[test]
    fn capture_is_paired_with_the_preceding_render_frame() {
        let mut backend = StreamingBackend::new(Fake::default());
        let render = vec![0.25; HOP_SAMPLES];
        let mic = vec![0.5; HOP_SAMPLES];
        let mut out = vec![f32::NAN; HOP_SAMPLES];
        backend.analyze_render(&render).unwrap();
        backend.process_capture(&mic, &mut out).unwrap();
        assert_eq!(backend.processor.calls, vec![(mic.clone(), render.clone())]);
        assert!(out.iter().all(|x| *x == 0.25));
        // The reference is consumed: a second capture without render refuses.
        assert!(matches!(
            backend.process_capture(&mic, &mut out),
            Err(Error::MissingReference)
        ));
    }

    #[test]
    fn wrong_frame_sizes_and_invalid_pcm_never_reach_the_runtime() {
        let mut backend = StreamingBackend::new(Fake::default());
        assert!(backend.analyze_render(&[0.0; 160]).is_err());
        backend.analyze_render(&[0.0; HOP_SAMPLES]).unwrap();
        let mut out = vec![0.0; HOP_SAMPLES];
        let mut bad = vec![0.0; HOP_SAMPLES];
        bad[7] = f32::NAN;
        assert!(backend.process_capture(&bad, &mut out).is_err());
        assert!(backend.processor.calls.is_empty());
    }

    #[test]
    fn runtime_failure_and_reset_are_reported_and_clear_the_pending_reference() {
        let mut backend = StreamingBackend::new(Fake {
            fail: true,
            ..Fake::default()
        });
        let mut out = vec![0.0; HOP_SAMPLES];
        backend.analyze_render(&[0.0; HOP_SAMPLES]).unwrap();
        assert!(matches!(
            backend.process_capture(&[0.0; HOP_SAMPLES], &mut out),
            Err(Error::Runtime(_))
        ));
        backend.analyze_render(&[0.0; HOP_SAMPLES]).unwrap();
        backend.reset().unwrap();
        assert_eq!(backend.processor.resets, 1);
        backend.processor.fail = false;
        assert!(matches!(
            backend.process_capture(&[0.0; HOP_SAMPLES], &mut out),
            Err(Error::MissingReference)
        ));
    }

    #[test]
    fn non_finite_runtime_output_is_rejected() {
        struct Nan;
        impl HopProcessor for Nan {
            fn process_hop(&mut self, _: &[f32], _: &[f32], out: &mut [f32]) -> Result<(), Error> {
                out.fill(f32::NAN);
                Ok(())
            }
            fn reset(&mut self) {}
        }
        let mut backend = StreamingBackend::new(Nan);
        let mut out = vec![0.0; HOP_SAMPLES];
        backend.analyze_render(&[0.0; HOP_SAMPLES]).unwrap();
        assert!(
            backend
                .process_capture(&[0.0; HOP_SAMPLES], &mut out)
                .is_err()
        );
    }

    /// Explicitly supplied trusted runtime and pinned v1.4 model, or skip.
    fn supplied() -> Option<(std::path::PathBuf, std::path::PathBuf)> {
        Some((
            std::env::var_os("FOTW_LOCALVQE_LIBRARY")?.into(),
            std::env::var_os("FOTW_LOCALVQE_MODEL")?.into(),
        ))
    }

    #[test]
    #[ignore = "requires an explicitly supplied trusted runtime and pinned model"]
    fn supplied_runtime_refuses_v1_2_for_the_app_allowlist_before_loading() {
        let (library, model) = supplied().expect("FOTW_LOCALVQE_LIBRARY/MODEL");
        let v12 = model.with_file_name("localvqe-v1.2-1.3M-f32.gguf");
        if v12.exists() {
            assert!(matches!(
                Runtime::load(&library, &v12, &[&V1_4_AEC], 1),
                Err(Error::Size)
            ));
        }
        let runtime = Runtime::load(&library, &model, &[&V1_4_AEC], 1).unwrap();
        assert_eq!(runtime.model(), &V1_4_AEC);
    }

    #[test]
    #[ignore = "requires an explicitly supplied trusted runtime and pinned model"]
    fn supplied_streaming_delay_matches_the_declared_delay() {
        let (library, model) = supplied().expect("FOTW_LOCALVQE_LIBRARY/MODEL");
        let runtime = Runtime::load(&library, &model, &[&V1_4_AEC], 2).unwrap();
        let mut backend = StreamingBackend::new(runtime);
        // Deterministic broadband near-end, silent reference: the model should
        // pass it through, so cross-correlation exposes the output delay.
        let mut state = 0x2545_f491_u32;
        let near: Vec<f32> = (0..HOP_SAMPLES * 200)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state as f32 / u32::MAX as f32 - 0.5) * 0.2
            })
            .collect();
        let zero = [0.0; HOP_SAMPLES];
        let mut out = Vec::with_capacity(near.len());
        let mut hop = [0.0; HOP_SAMPLES];
        for frame in near.chunks_exact(HOP_SAMPLES) {
            backend.analyze_render(&zero).unwrap();
            backend.process_capture(frame, &mut hop).unwrap();
            out.extend_from_slice(&hop);
        }
        let skip = HOP_SAMPLES * 40;
        let best = (0..HOP_SAMPLES * 3)
            .max_by(|&a, &b| {
                let c = |lag: usize| -> f64 {
                    (skip..near.len() - lag)
                        .map(|i| f64::from(near[i]) * f64::from(out[i + lag]))
                        .sum()
                };
                c(a).total_cmp(&c(b))
            })
            .unwrap();
        eprintln!("measured LocalVQE streaming delay: {best} samples");
        assert_eq!(best, StreamingBackend::<Runtime>::DELAY_SAMPLES);
    }
}
