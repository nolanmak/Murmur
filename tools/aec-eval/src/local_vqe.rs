//! Explicit local assets only; this evaluator never downloads a model.
//! Verification and the native ABI are shared with the app's experimental
//! backend (`fotw_pipeline::localvqe`), so both measure the same code.
use super::*;
use fotw_pipeline::localvqe::{self, PinnedModel, Runtime, V1_2, V1_4_AEC};
use std::{ffi::OsString, path::Path};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
/// Both public files are admitted for evaluation; the app admits v1.4 only.
const EVALUATED: [&PinnedModel; 2] = [&V1_2, &V1_4_AEC];

fn paths<'a>(
    args: &'a [OsString],
    flag: &str,
) -> Result<(&'static PinnedModel, &'a Path, &'a Path)> {
    if args.len() != 2 {
        return Err(format!("use {flag} TRUSTED_LIBRARY VERIFIED_MODEL").into());
    }
    let (library, model_path) = (Path::new(&args[0]), Path::new(&args[1]));
    // Validate the allowlisted model before loading any native code.
    let model = localvqe::verify(model_path, &EVALUATED)?;
    Ok((model, library, model_path))
}

/// Every load is pinned to the one model the report names, so a file swapped
/// between cases cannot be measured under the first file's identity.
fn load(library: &Path, model_path: &Path, model: &'static PinnedModel) -> Result<Runtime> {
    // SAFETY: the operator explicitly supplies a runtime they built from the
    // pinned LocalVQE revision (see README); only the model can be verified.
    Ok(unsafe { Runtime::load(library, model_path, &[model], 2) }?)
}

pub(super) fn run(args: &[OsString]) -> Result<()> {
    let (model, library, model_path) = paths(args, "--local-vqe-signals")?;
    let mut fixtures = Vec::new();
    for (label, far_seed, near_seed, taps) in [
        (
            "original",
            127,
            915,
            [(640, 0.6), (1120, 0.25), (1560, 0.1)],
        ),
        (
            "unseen-short",
            621,
            8901,
            [(96, 0.5), (512, 0.24), (1408, 0.08)],
        ),
        (
            "unseen-long",
            7311,
            8932,
            [(224, 0.45), (992, 0.25), (2016, 0.14)],
        ),
    ] {
        let far = signal(far_seed);
        let near = signal(near_seed);
        let zero = vec![0.0; SAMPLES];
        let echo = room_response(&far, &taps, 0.0);
        let mut results = Vec::new();
        for backend in ["passthrough", model.name] {
            let mut lag = 0;
            for (case, clean, reference) in [
                ("near-only", &near, &zero),
                ("echo-only", &zero, &far),
                ("double-talk", &near, &far),
            ] {
                let mic: Vec<_> = clean
                    .iter()
                    .zip(if case == "near-only" { &zero } else { &echo })
                    .map(|(n, e)| n + e)
                    .collect();
                let started = Instant::now();
                let out = if backend == "passthrough" {
                    mic.clone()
                } else {
                    load(library, model_path, model)?.process_batch(&mic, reference)?
                };
                let wall_ms = started.elapsed().as_secs_f64() * 1000.0;
                if case == "near-only" {
                    lag = delay(&near, &out);
                }
                results.push(serde_json::json!({"backend":backend,"case":case,"metrics":metrics(clean,if case=="near-only" {&zero}else{&echo},&out,lag),"wall_ms_including_model_load":wall_ms}));
            }
        }
        fixtures.push(serde_json::json!({"fixture":label,"far_seed":far_seed,"near_seed":near_seed,"room_taps":taps,"signal_qualification":quality_report(&results),"results":results}));
    }
    println!(
        "{}",
        serde_json::json!({"hardware":hardware(),"synthetic_only":true,"synthetic_near_is_not_speech":true,"model":model.name,"model_sha256":model.sha256,"joint_noise_reduction":model.joint_noise_reduction,"additional_noise_gate_enabled":false,"cpu_threads":2,"sample_rate_hz":RATE,"audio_seconds_per_case":SAMPLES/RATE,"warmup_seconds":WARMUP/RATE,"metric_tail_excluded_samples":FRAME*2,"fixtures":fixtures,"aggregate":aggregate_quality(&fixtures),"candidate_selected_for_app":false,"clock_fault_recovery_qualified":false,"speech_retention_qualified":false,"backend_tail_drained":false})
    );
    Ok(())
}

/// The app path: the streaming hop API behind the same adapter, bandlimited
/// reference and timestamp recovery as the native clocked controls.
#[cfg(feature = "native-webrtc")]
pub(super) fn run_clocked(args: &[OsString]) -> Result<()> {
    let (model, library, model_path) = paths(args, "--local-vqe-clocked-signals")?;
    // Load once up front so an unusable runtime fails before any fixture.
    drop(load(library, model_path, model)?);
    let mut failure = None;
    let mut run = |far: &[f32],
                   mic: &[f32],
                   render: &[fotw_pipeline::ring::CaptureObservation],
                   capture: &[fotw_pipeline::ring::CaptureObservation]| {
        match load(library, model_path, model) {
            Ok(runtime) => clocked::run_backend(
                localvqe::StreamingBackend::new(runtime),
                far,
                mic,
                render,
                capture,
                true,
                true,
            ),
            Err(error) => {
                failure.get_or_insert_with(|| error.to_string());
                (mic.to_vec(), serde_json::Value::Null)
            }
        }
    };
    let name: &'static str = match model.name {
        "localvqe-v1.4-aec-200K-f32" => "localvqe-v1.4-aec-200K-f32-streaming",
        _ => "localvqe-v1.2-1.3M-f32-streaming",
    };
    let mut report = clocked::candidate_probe((name, &mut run));
    if let Some(error) = failure {
        return Err(format!("LocalVQE runtime failed during the probe: {error}").into());
    }
    report["model"] = model.name.into();
    report["model_sha256"] = model.sha256.into();
    report["joint_noise_reduction"] = model.joint_noise_reduction.into();
    report["cpu_threads"] = 2.into();
    report["additional_noise_gate_enabled"] = false.into();
    report["streaming_hop_samples"] = localvqe::HOP_SAMPLES.into();
    report["declared_delay_samples"] = localvqe::StreamingBackend::<Runtime>::DELAY_SAMPLES.into();
    report["synthetic_near_is_not_speech"] = true.into();
    report["speech_retention_qualified"] = false.into();
    println!("{report}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn refused(bytes: Vec<u8>) -> String {
        let path = std::env::temp_dir().join(format!(
            "fotw-localvqe-eval-{}-{}",
            std::process::id(),
            bytes.len()
        ));
        std::fs::write(&path, bytes).unwrap();
        let result = run(&[
            OsString::from("/no/such/native-library"),
            path.clone().into_os_string(),
        ]);
        std::fs::remove_file(path).unwrap();
        result.unwrap_err().to_string()
    }
    #[test]
    fn invalid_model_is_rejected_before_loading_native_code() {
        let error = refused(Vec::new());
        assert!(error.contains("unapproved LocalVQE model size"), "{error}");
    }
    #[test]
    fn correct_length_does_not_admit_unknown_weights() {
        let error = refused(vec![0; 5_173_088]);
        assert!(
            error.contains("unapproved LocalVQE model checksum"),
            "{error}"
        );
    }
    #[test]
    #[ignore = "requires an explicitly supplied trusted local runtime; no models"]
    fn supplied_native_runtime_rejects_a_missing_model() {
        let library =
            std::env::var_os("FOTW_LOCALVQE_LIBRARY").expect("provide the owned runtime library");
        let missing =
            std::env::temp_dir().join(format!("fotw-localvqe-absent-{}.gguf", std::process::id()));
        assert!(!missing.exists());
        let error = load(Path::new(&library), &missing, &V1_4_AEC)
            .err()
            .expect("missing model must fail")
            .to_string();
        assert!(error.contains("could not be read"), "{error}");
    }
}
