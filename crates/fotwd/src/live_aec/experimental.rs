//! EXPERIMENTAL, UNQUALIFIED echo cancellation for one recording.
//!
//! Off unless `FOTW_EXPERIMENTAL_AEC=localvqe-v1.4` is set in a build compiled
//! with the `experimental-aec` feature. The caller supplies a trusted LocalVQE
//! runtime and the pinned v1.4 model by absolute path; nothing is downloaded,
//! and the model's exact size and SHA256 are checked before native code loads.
//! With the flag off, nothing here touches the filesystem and recording takes
//! exactly the default path. Qualification gates are unchanged and not met
//! (see `tools/aec-eval/README.md`).
use super::Processing;
use crate::failover::processing::Descriptor;
use fotw_pipeline::{
    aec::Config as AdapterConfig,
    aec_worker::Config,
    localvqe::{self, Runtime, StreamingBackend},
};
use std::{ffi::OsString, path::PathBuf};

/// Opt-in switch. Absent, empty or `off` leaves recording unchanged.
pub const FLAG: &str = "FOTW_EXPERIMENTAL_AEC";
/// Absolute path to a trusted LocalVQE runtime built at the pinned revision.
pub const LIBRARY: &str = "FOTW_EXPERIMENTAL_AEC_LIBRARY";
/// Absolute path to the pinned `localvqe-v1.4-aec-200K-f32.gguf`.
pub const MODEL: &str = "FOTW_EXPERIMENTAL_AEC_MODEL";
/// The only accepted value that turns processing on.
pub const LOCALVQE_V1_4: &str = "localvqe-v1.4";
/// User-facing label wherever the backend is active.
pub const LABEL: &str = "EXPERIMENTAL echo cancellation (LocalVQE v1.4, unqualified)";

/// The resolved opt-in, before any file is opened.
#[derive(Debug, PartialEq, Eq)]
pub enum Setting {
    /// Default: no processing is constructed.
    Off,
    /// Explicitly requested LocalVQE v1.4 with caller-supplied assets.
    LocalVqe {
        /// Trusted runtime library.
        library: PathBuf,
        /// Model file; must match the pinned v1.4 checksum.
        model: PathBuf,
    },
}

/// Resolve the opt-in from `lookup` (the process environment in production).
/// Asset paths are read only after the flag explicitly enables processing.
///
/// # Errors
/// An unknown flag value, or a missing/relative asset path when enabled.
pub fn setting(lookup: impl Fn(&str) -> Option<OsString>) -> Result<Setting, String> {
    let flag = lookup(FLAG).unwrap_or_default();
    let flag = flag.to_string_lossy();
    if flag.is_empty() || flag.eq_ignore_ascii_case("off") {
        return Ok(Setting::Off);
    }
    if flag != LOCALVQE_V1_4 {
        return Err(format!(
            "{FLAG} must be `{LOCALVQE_V1_4}` or `off`; `{flag}` is not recognized"
        ));
    }
    let path = |key: &str| {
        lookup(key)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or_else(|| format!("{FLAG}={LOCALVQE_V1_4} requires an absolute {key}"))
    };
    Ok(Setting::LocalVqe {
        library: path(LIBRARY)?,
        model: path(MODEL)?,
    })
}

/// Worker shape for one 256-sample LocalVQE hop with its one-hop delay.
fn config() -> Config {
    use fotw_pipeline::localvqe::HOP_SAMPLES;
    Config {
        adapter: AdapterConfig {
            frame_samples: HOP_SAMPLES,
            delay_samples: StreamingBackend::<Runtime>::DELAY_SAMPLES,
            max_wait_samples: HOP_SAMPLES * 2,
            max_reference_samples: HOP_SAMPLES * 4,
        },
        // Sixteen queued blocks absorb the runtime's measured p99/max hop spikes.
        queued_blocks: 16,
        block_samples: 320,
        pending_samples: 16_000,
        deadline_ms: 500,
    }
}

/// Build the single-use processor for an enabled setting.
///
/// # Errors
/// Model verification, runtime loading or worker construction failed.
pub fn processing(setting: &Setting) -> Result<Option<Processing>, String> {
    let Setting::LocalVqe { library, model } = setting else {
        return Ok(None);
    };
    // Only the pinned v1.4 echo-only file is admitted; v1.2 lost near-end
    // words in evaluation. Verification runs before the runtime is opened.
    // SAFETY: the runtime path comes only from the user's explicit opt-in
    // (FOTW_EXPERIMENTAL_AEC_LIBRARY, absolute); the documented contract is a
    // LocalVQE build at the pinned revision that they trust to load.
    let runtime = unsafe { Runtime::load(library, model, &[&localvqe::V1_4_AEC], 2) }
        .map_err(|e| e.to_string())?;
    let descriptor = Descriptor {
        backend: "localvqe".into(),
        version: "7f61cd05095d".into(),
        profile: "v1.4-aec-200K-f32-experimental".into(),
    };
    Processing::new(StreamingBackend::new(runtime), config(), descriptor).map(Some)
}

/// What a recording start does with the opt-in.
#[derive(Debug)]
pub struct Admission {
    /// Processor to admit, or `None` for the unchanged default path.
    pub processing: Option<Processing>,
    /// User-facing line: the experimental label, or why it was not loaded.
    pub notice: Option<String>,
}

/// Resolve and load for one recording. A misconfigured or refused experiment
/// never blocks recording: it falls back to the unchanged default path and
/// says so.
pub fn admit(lookup: impl Fn(&str) -> Option<OsString>) -> Admission {
    match setting(lookup).and_then(|s| processing(&s)) {
        Ok(processing) => Admission {
            notice: processing.is_some().then(|| LABEL.to_owned()),
            processing,
        },
        Err(error) => Admission {
            processing: None,
            notice: Some(format!(
                "{LABEL} was not loaded; recording without it: {error}"
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, collections::HashMap};

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, OsString> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OsString::from(v)))
            .collect()
    }

    #[test]
    fn absent_empty_or_off_is_off_without_reading_asset_paths() {
        for flag in [None, Some(""), Some("off"), Some("OFF")] {
            let read = RefCell::new(Vec::new());
            let mut vars = env(&[(LIBRARY, "relative/lib"), (MODEL, "/no/such/model")]);
            if let Some(flag) = flag {
                vars.insert(FLAG.into(), flag.into());
            }
            let result = setting(|key| {
                read.borrow_mut().push(key.to_owned());
                vars.get(key).cloned()
            });
            assert_eq!(result, Ok(Setting::Off), "{flag:?}");
            assert_eq!(*read.borrow(), vec![FLAG.to_owned()], "{flag:?}");
        }
    }

    #[test]
    fn unknown_values_are_refused_rather_than_guessed() {
        for flag in ["on", "1", "true", "localvqe", "localvqe-v1.2"] {
            let vars = env(&[(FLAG, flag)]);
            let error = setting(|k| vars.get(k).cloned()).unwrap_err();
            assert!(error.contains(FLAG), "{error}");
        }
    }

    #[test]
    fn enabling_requires_two_absolute_asset_paths() {
        for vars in [
            env(&[(FLAG, LOCALVQE_V1_4)]),
            env(&[(FLAG, LOCALVQE_V1_4), (LIBRARY, "/lib/liblocalvqe.dylib")]),
            env(&[(FLAG, LOCALVQE_V1_4), (MODEL, "/m/model.gguf")]),
            env(&[
                (FLAG, LOCALVQE_V1_4),
                (LIBRARY, "liblocalvqe.dylib"),
                (MODEL, "/m/model.gguf"),
            ]),
            env(&[
                (FLAG, LOCALVQE_V1_4),
                (LIBRARY, "/lib/liblocalvqe.dylib"),
                (MODEL, "model.gguf"),
            ]),
        ] {
            assert!(setting(|k| vars.get(k).cloned()).is_err(), "{vars:?}");
        }
        let vars = env(&[
            (FLAG, LOCALVQE_V1_4),
            (LIBRARY, "/lib/liblocalvqe.dylib"),
            (MODEL, "/m/model.gguf"),
        ]);
        assert_eq!(
            setting(|k| vars.get(k).cloned()),
            Ok(Setting::LocalVqe {
                library: "/lib/liblocalvqe.dylib".into(),
                model: "/m/model.gguf".into(),
            })
        );
    }

    #[test]
    fn off_constructs_no_processor() {
        assert!(processing(&Setting::Off).unwrap().is_none());
    }

    #[test]
    fn unpinned_weights_are_refused_before_the_runtime_is_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("localvqe-v1.4-aec-200K-f32.gguf");
        std::fs::write(&model, vec![0_u8; 2_924_224]).unwrap();
        let error = processing(&Setting::LocalVqe {
            // Never opened: verification refuses first.
            library: dir.path().join("no-such-runtime.dylib"),
            model,
        })
        .unwrap_err();
        assert!(error.contains("checksum"), "{error}");
    }

    #[test]
    fn a_refused_experiment_falls_back_to_the_default_path_and_says_so() {
        let vars = env(&[(FLAG, "on")]);
        let admission = admit(|k| vars.get(k).cloned());
        assert!(admission.processing.is_none());
        let notice = admission.notice.unwrap();
        assert!(notice.contains("not loaded"), "{notice}");
        assert!(notice.contains("EXPERIMENTAL"), "{notice}");

        let off = admit(|_| None);
        assert!(off.processing.is_none());
        assert!(off.notice.is_none(), "the default path prints nothing");
    }

    #[test]
    #[ignore = "requires an explicitly supplied trusted runtime and pinned model"]
    fn supplied_assets_load_a_labelled_single_use_processor() {
        let vars: HashMap<String, OsString> = [
            (FLAG, Some(OsString::from(LOCALVQE_V1_4))),
            (LIBRARY, std::env::var_os("FOTW_LOCALVQE_LIBRARY")),
            (MODEL, std::env::var_os("FOTW_LOCALVQE_MODEL")),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.expect("FOTW_LOCALVQE_LIBRARY/MODEL")))
        .collect();
        let admission = admit(|k| vars.get(k).cloned());
        let processing = admission.processing.expect("loaded");
        assert_eq!(admission.notice.as_deref(), Some(LABEL));
        let prepared = processing.take().unwrap();
        assert_eq!(prepared.descriptor.backend, "localvqe");
        assert_eq!(
            prepared.descriptor.profile,
            "v1.4-aec-200K-f32-experimental"
        );
        assert!(processing.take().is_err(), "single use");
    }
}
