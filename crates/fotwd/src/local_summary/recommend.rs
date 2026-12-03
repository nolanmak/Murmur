//! Offline recommendations and fresh admission for a selected catalog configuration.

use super::{
    catalog::{Catalog, CatalogModel, Qualification},
    probe::{DeviceProfile, version_parts},
};
use fotw_summarize::local_model::{
    AdmissionError, MemoryBudget, ModelCandidate, Preference, QualityEvidence, Rejection,
    RejectionReason, memory_budget, select_models,
};
use serde::{Deserialize, Serialize};

/// The only model identity that needs to survive restart. Configuration
/// changes require explicit selection again, including changes to its evidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectedConfiguration {
    /// Stable catalog configuration ID.
    pub id: String,
    /// Digest of the exact reviewed configuration, including model/runtime identity.
    pub sha256: String,
}

/// Task requirements and persisted user preferences.
pub struct Requirements<'a> {
    /// Required catalog language code.
    pub language: &'a str,
    /// Minimum input window, including prompt and template overhead.
    pub input_tokens: usize,
    /// Minimum generation allowance.
    pub output_tokens: usize,
    /// Speed and quality ordering.
    pub preference: Preference,
    /// Optional upper limit on whole-runtime memory.
    pub memory_cap_bytes: Option<u64>,
}

/// Installed package identity from the local provisioning verifier. Only an
/// exact model/runtime match removes setup costs. Loading still verifies bytes.
#[derive(Clone, Debug)]
pub struct InstalledPackage {
    /// Verified model package digest.
    pub(super) model_sha256: String,
    /// Verified runtime package digest.
    pub(super) runtime_sha256: String,
    pub(super) path: std::path::PathBuf,
}

impl InstalledPackage {
    /// Directory containing the pinned model and runtime artifacts.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }
}

/// Confidence of the latency used for ranking. Catalog benchmarks are a
/// hardware-class measurement and cannot grant Verified on this Mac.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LatencyEvidence {
    /// Extrapolated/default complete-job latency.
    Estimate,
    /// Complete-job benchmark on matching Mac model, OS and RAM.
    MatchingHardwareBenchmark,
}

/// Confidence in live admission, independently of task quality and latency.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FitEvidence {
    /// The current probe is within budget for the conservative estimate.
    Estimated,
}

/// A compatible, quality-qualified configuration with estimated live fit.
#[derive(Debug, Serialize)]
pub struct Choice {
    /// Save this identity if explicitly selected.
    pub selection: SelectedConfiguration,
    /// Catalog artifact ID used by explicit provisioning.
    pub model_id: String,
    /// User-facing model name.
    pub label: String,
    /// Exact tested context allocation, including input and output.
    pub context_tokens: usize,
    /// Maximum rendered input after the full output and framing allowances.
    pub input_budget_tokens: usize,
    /// Exact tested output ceiling.
    pub output_tokens: usize,
    /// Tested CPU thread configuration.
    pub threads: u32,
    /// Confidence in live memory fit.
    pub fit: FitEvidence,
    /// Quantization of the exact pinned model.
    pub quantization: String,
    /// Supported task languages.
    pub languages: Vec<String>,
    /// Model and runtime licenses.
    pub licenses: [String; 2],
    /// Obligations for distributing the model.
    pub redistribution: String,
    /// Pinned model repository.
    pub source_repository: String,
    /// Pinned upstream model revision.
    pub source_revision: String,
    /// Conservative whole-runtime memory estimate in bytes.
    pub estimated_peak_bytes: u64,
    /// Observed private high-water bytes on the report host, including helpers.
    pub measured_peak_private_bytes: u64,
    /// Physical unified memory on the report host.
    pub measured_on_physical_bytes: u64,
    /// Observed shared mappings, accounted separately.
    pub measured_peak_shared_bytes: u64,
    /// Downloaded model file set digest.
    pub model_sha256: String,
    /// Downloaded runtime archive digest.
    pub runtime_sha256: String,
    /// Digest of the passing task-quality report.
    pub report_sha256: String,
    /// Frozen report configuration digest, including task and decoding settings.
    pub qualification_configuration_sha256: String,
    /// Pinned report revision.
    pub report_revision: String,
    /// Task score after frozen qualification gates.
    pub quality_basis_points: u16,
    /// Estimated or benchmarked complete-job latency in milliseconds.
    pub completion_ms: u64,
    /// Where the ranking latency came from.
    pub latency_evidence: LatencyEvidence,
    /// Remaining package bytes assuming no reusable staged download.
    pub download_bytes: u64,
    /// Additional bounded staging bytes, excluding the free-space reserve.
    pub staging_bytes: u64,
}

/// Offline options with the first choice recommended by the current preference.
#[derive(Debug, Serialize)]
pub struct Recommendations {
    /// Byte budget computed from the same observation used to filter.
    pub budget: MemoryBudget,
    /// Ordered eligible options. Empty means retry, change requirements, or
    /// wait for another qualified local model.
    pub choices: Vec<Choice>,
    /// Configuration-level reasons and artifact IDs lacking qualification.
    pub rejected: Vec<Rejection>,
}

/// A saved model may become unsafe or stale without choosing a replacement.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// Platform or current headroom could not be admitted.
    #[error("{0}; retry after freeing resources")]
    Host(#[from] AdmissionError),
    /// The saved identity no longer matches the catalog.
    #[error("Local summary configuration changed; review the catalog and select again")]
    SelectionChanged,
    /// The choice is no longer eligible.
    #[error(
        "Local summary configuration refused ({0:?}); retry or select a smaller eligible model"
    )]
    Ineligible(RejectionReason),
    /// Application policy does not allow the job.
    #[error("Current privacy policy does not allow this local summary job")]
    Privacy,
    /// The exact package must be installed by explicit setup first.
    #[error("Install the selected local model and runtime before summarizing")]
    SetupRequired,
}

impl Catalog {
    /// Evaluate the current probe and the bundled metadata. No filesystem
    /// mutation, download, process load or network access occurs.
    ///
    /// # Errors
    /// Unsupported host, unknown headroom, or elevated memory pressure.
    pub fn recommend(
        &self,
        host: &DeviceProfile,
        requirements: &Requirements<'_>,
        installed: &[InstalledPackage],
    ) -> Result<Recommendations, AdmissionError> {
        let budget = memory_budget(host.memory, requirements.memory_cap_bytes)?;
        let mut unqualified = Vec::new();
        let mut rows = Vec::new();
        for model in self.models() {
            if model.qualification.is_empty() {
                unqualified.push(Rejection {
                    id: model.id.clone(),
                    reason: RejectionReason::MissingQualification,
                });
            }
            for profile in &model.qualification {
                rows.push(self.candidate(model, profile, host, requirements, installed));
            }
        }
        let candidates: Vec<_> = rows
            .iter()
            .map(|(candidate, _)| candidate.clone())
            .collect();
        let ordered = select_models(
            &candidates,
            budget,
            host.available_disk_bytes,
            requirements.preference,
        );
        let mut choices: std::collections::HashMap<_, _> = rows
            .into_iter()
            .map(|(candidate, choice)| (candidate.id, choice))
            .collect();
        Ok(Recommendations {
            budget,
            choices: ordered
                .eligible
                .iter()
                .map(|id| choices.remove(id).unwrap())
                .collect(),
            rejected: ordered.rejected.into_iter().chain(unqualified).collect(),
        })
    }

    /// Reobserve the host at the actual load/job boundary and check the exact
    /// saved choice. Call after acquiring the service's exclusive runtime
    /// lease and after any queue wait. The probe may report that lease's
    /// resident private bytes for this same configuration only.
    ///
    /// # Errors
    /// Policy, identity, installation and current resource budget may each
    /// refuse admission. There is no side effect or automatic replacement.
    pub fn admit_selected(
        &self,
        observe: impl FnOnce() -> DeviceProfile,
        requirements: &Requirements<'_>,
        installed: &[InstalledPackage],
        selected: &SelectedConfiguration,
        privacy_allowed: bool,
    ) -> Result<Choice, Refusal> {
        if !privacy_allowed {
            return Err(Refusal::Privacy);
        }
        let (model, profile) = self
            .models()
            .iter()
            .find_map(|model| {
                model
                    .qualification
                    .iter()
                    .find(|profile| profile.id == selected.id)
                    .map(|profile| (model, profile))
            })
            .ok_or(Refusal::SelectionChanged)?;
        if profile.digest() != selected.sha256 {
            return Err(Refusal::SelectionChanged);
        }
        let host = observe();
        let budget = memory_budget(host.memory, requirements.memory_cap_bytes)?;
        let (candidate, choice) = self.candidate(model, profile, &host, requirements, installed);
        let ranked = select_models(
            &[candidate],
            budget,
            host.available_disk_bytes,
            requirements.preference,
        );
        if let Some(rejection) = ranked.rejected.first() {
            return Err(Refusal::Ineligible(rejection.reason));
        }
        if choice.download_bytes != 0 {
            return Err(Refusal::SetupRequired);
        }
        Ok(choice)
    }

    fn candidate(
        &self,
        model: &CatalogModel,
        profile: &Qualification,
        host: &DeviceProfile,
        requirements: &Requirements<'_>,
        installed: &[InstalledPackage],
    ) -> (ModelCandidate, Choice) {
        let installed = installed.iter().any(|package| {
            package.model_sha256 == profile.model_sha256
                && package.runtime_sha256 == profile.runtime_sha256
        });
        let runtime = self.runtime();
        // Include the runtime copy made by the loader; for uninstalled
        // packages use the larger provisioning staging bound.
        let (download_bytes, staging_bytes) = if installed {
            (0, runtime.files.iter().map(|file| file.bytes).sum())
        } else {
            (
                model
                    .download_bytes()
                    .unwrap()
                    .saturating_add(runtime.archive_bytes),
                runtime.unpack_extra_bytes,
            )
        };
        let benchmark = profile.benchmark.as_ref().filter(|sample| {
            host.hardware_model.as_deref() == Some(sample.hardware_model.as_str())
                && host.macos_version.as_deref() == Some(sample.macos_version.as_str())
                && host.memory.physical_bytes == Some(profile.physical_bytes)
        });
        let (completion_ms, latency_evidence) = benchmark.map_or(
            (profile.estimated_completion_ms, LatencyEvidence::Estimate),
            |sample| {
                (
                    sample.completion_ms,
                    LatencyEvidence::MatchingHardwareBenchmark,
                )
            },
        );
        let input_budget_tokens = profile.context_tokens - profile.output_tokens - 8;
        let version_supported = host
            .macos_version
            .as_deref()
            .and_then(version_parts)
            .is_some_and(|version| version >= version_parts(&profile.minimum_macos).unwrap());
        let compatible = version_supported
            && host
                .logical_cpus
                .is_some_and(|cpus| cpus >= profile.threads)
            && profile
                .languages
                .iter()
                .any(|language| language == requirements.language)
            && requirements.input_tokens > 0
            && requirements.output_tokens > 0
            && requirements.output_tokens <= profile.output_tokens
            && requirements.input_tokens <= input_budget_tokens;
        let candidate = ModelCandidate {
            id: profile.id.clone(),
            model_sha256: profile.model_sha256.clone(),
            runtime_sha256: profile.runtime_sha256.clone(),
            compatible,
            peak_private_bytes: profile.estimated_peak_bytes,
            download_remaining_bytes: download_bytes,
            unpack_extra_bytes: staging_bytes,
            predicted_completion_ms: completion_ms,
            quality: Some(QualityEvidence {
                report_sha256: profile.report_sha256.clone(),
                model_sha256: profile.model_sha256.clone(),
                runtime_sha256: profile.runtime_sha256.clone(),
                configuration_id: profile.id.clone(),
                score_basis_points: profile.score_basis_points,
            }),
        };
        let choice = Choice {
            selection: SelectedConfiguration {
                id: profile.id.clone(),
                sha256: profile.digest(),
            },
            model_id: model.id.clone(),
            label: model.label.clone(),
            context_tokens: profile.context_tokens,
            input_budget_tokens,
            output_tokens: profile.output_tokens,
            threads: profile.threads,
            fit: FitEvidence::Estimated,
            quantization: model.quantization.clone(),
            languages: profile.languages.clone(),
            licenses: [model.license.clone(), runtime.license.clone()],
            redistribution: profile.redistribution.clone(),
            source_repository: model.repository.clone(),
            source_revision: model.revision.clone(),
            estimated_peak_bytes: profile.estimated_peak_bytes,
            measured_peak_private_bytes: profile.peak_private_bytes,
            measured_on_physical_bytes: profile.physical_bytes,
            measured_peak_shared_bytes: profile.peak_shared_bytes,
            model_sha256: profile.model_sha256.clone(),
            runtime_sha256: profile.runtime_sha256.clone(),
            report_sha256: profile.report_sha256.clone(),
            qualification_configuration_sha256: profile.configuration_sha256.clone(),
            report_revision: profile.report_revision.clone(),
            quality_basis_points: profile.score_basis_points,
            completion_ms,
            latency_evidence,
            download_bytes,
            staging_bytes,
        };
        (candidate, choice)
    }
}
