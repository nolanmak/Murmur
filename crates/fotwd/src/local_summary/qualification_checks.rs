use super::{
    Catalog,
    tests::{fixture, load},
};
use serde_json::{Value, json};

use crate::local_summary::{
    probe::DeviceProfile,
    recommend::{FitEvidence, InstalledPackage, LatencyEvidence, Refusal, Requirements},
};
use fotw_summarize::local_model::{
    AdmissionError, GIB, HardwareSnapshot, MemoryPressure, Preference, RejectionReason,
};

#[test]
fn inventory_accepts_an_identity_bound_qualification_configuration() {
    let mut manifest = fixture();
    add_qualification(&mut manifest);
    assert!(
        load(&manifest).is_ok(),
        "curated qualification must be loadable"
    );
}

fn add_qualification(manifest: &mut Value) {
    manifest["models"][0]["qualification"] = serde_json::from_str(include_str!(
        "../../tests/fixtures/local_summary_qualification.json"
    ))
    .unwrap();
}

fn device(gib: u64) -> DeviceProfile {
    DeviceProfile {
        memory: HardwareSnapshot {
            supported_platform: true,
            physical_bytes: Some(gib * GIB),
            available_bytes: Some(gib * GIB),
            owned_resident_bytes: 0,
            pressure: Some(MemoryPressure::Normal),
        },
        logical_cpus: Some(16),
        performance_cpus: Some(8),
        available_disk_bytes: Some(2000 * GIB),
        hardware_model: Some("MacFixture".into()),
        macos_version: Some("26.1".into()),
    }
}

fn requirements() -> Requirements<'static> {
    Requirements {
        language: "en",
        input_tokens: 2048,
        output_tokens: 512,
        preference: Preference::HigherQuality,
        memory_cap_bytes: None,
    }
}

fn qualified_fixture() -> Value {
    let mut manifest = fixture();
    add_qualification(&mut manifest);
    let large = manifest["models"][0].clone();
    for (id, context, footprint, score, completion_ms) in [
        ("small-4k", 4096, 2, 9000, 10000),
        ("medium-8k", 8192, 9, 9350, 60000),
        ("medium-16k", 16384, 34, 9600, 120000),
        ("large-24k", 24576, 130, 9700, 300000),
    ] {
        let mut model = large.clone();
        model["id"] = json!(id);
        let mut profile = model
            .as_object_mut()
            .unwrap()
            .remove("qualification")
            .unwrap();
        model["files"][0]["bytes"] = json!(footprint * GIB / 2);
        model["files"][1]["bytes"] = json!(footprint * GIB / 4);
        let mut inventory = fixture();
        inventory["models"] = json!([model]);
        let parsed = load(&inventory).unwrap();

        profile[0]["model_sha256"] = json!(parsed.models()[0].package_sha256());
        profile[0]["id"] = json!(id);
        profile[0]["context_tokens"] = json!(context);
        profile[0]["peak_private_bytes"] = json!(footprint * GIB);
        profile[0]["peak_shared_bytes"] = json!(0);
        profile[0]["estimated_peak_bytes"] = json!(footprint * GIB);
        profile[0]["score_basis_points"] = json!(score);
        profile[0]["estimated_completion_ms"] = json!(completion_ms);
        model["qualification"] = profile;
        manifest["models"].as_array_mut().unwrap().push(model);
    }
    manifest
}

#[test]
fn catalog_ranking_reaches_larger_configurations_without_a_capacity_table() {
    let catalog = load(&qualified_fixture()).unwrap();
    let mut requirements = requirements();
    for (gib, best) in [
        (8, "small-4k"),
        (16, "medium-8k"),
        (24, "medium-8k"),
        (32, "medium-8k"),
        (36, "medium-8k"),
        (48, "medium-8k"),
        (64, "medium-16k"),
        (96, "medium-16k"),
        (128, "medium-16k"),
        (192, "large-24k"),
        (256, "large-24k"),
        (512, "large-32k"),
        (1024, "large-32k"),
    ] {
        let result = catalog.recommend(&device(gib), &requirements, &[]).unwrap();
        assert_eq!(result.choices[0].selection.id, best, "{gib} GiB");
        assert_eq!(result.choices[0].fit, FitEvidence::Estimated);
    }

    requirements.preference = Preference::Faster;
    let result = catalog.recommend(&device(512), &requirements, &[]).unwrap();
    assert_eq!(result.choices[0].selection.id, "small-4k");
    assert_eq!(result.choices.last().unwrap().selection.id, "large-32k");

    requirements.input_tokens = 25_000;
    assert!(
        catalog
            .recommend(&device(128), &requirements, &[])
            .unwrap()
            .choices
            .is_empty()
    );
    let result = catalog.recommend(&device(512), &requirements, &[]).unwrap();
    assert_eq!(result.choices.len(), 1);
    assert_eq!(result.choices[0].selection.id, "large-32k");
}

#[test]
fn benchmark_on_matching_hardware_keeps_live_fit_estimated() {
    let mut manifest = fixture();
    add_qualification(&mut manifest);
    manifest["models"][0]["qualification"][0]["benchmark"] = json!({
        "hardware_model":"MacFixture", "macos_version":"26.1", "completion_ms":42000
    });
    let catalog = load(&manifest).unwrap();
    let mut host = device(512);
    let measured = catalog.recommend(&host, &requirements(), &[]).unwrap();
    assert_eq!(measured.choices[0].fit, FitEvidence::Estimated);
    assert_eq!(
        measured.choices[0].latency_evidence,
        LatencyEvidence::MatchingHardwareBenchmark
    );
    assert_eq!(measured.choices[0].completion_ms, 42_000);
    host.hardware_model = Some("OtherMacFixture".into());
    let estimated = catalog.recommend(&host, &requirements(), &[]).unwrap();
    assert_eq!(
        estimated.choices[0].latency_evidence,
        LatencyEvidence::Estimate
    );
    assert_eq!(estimated.choices[0].completion_ms, 900_000);
}

#[test]
fn runtime_configuration_requires_a_supported_version_and_known_compute() {
    let mut manifest = fixture();
    add_qualification(&mut manifest);
    manifest["models"][0]["qualification"][0]["minimum_macos"] = json!("26.1.2");
    let catalog = load(&manifest).unwrap();
    let mut host = device(512);
    let evaluate = |host: &DeviceProfile| catalog.recommend(host, &requirements(), &[]).unwrap();
    assert_eq!(
        evaluate(&host).rejected[0].reason,
        RejectionReason::Incompatible
    );
    host.macos_version = Some("26.1.2".into());
    assert_eq!(evaluate(&host).choices.len(), 1);
    host.logical_cpus = None;
    assert_eq!(
        evaluate(&host).rejected[0].reason,
        RejectionReason::Incompatible
    );
}

#[test]
fn live_admission_rechecks_saved_manual_choice_and_retains_it_on_refusal() {
    let manifest = qualified_fixture();
    let catalog = load(&manifest).unwrap();
    let requirements = requirements();
    let eligible = catalog.recommend(&device(512), &requirements, &[]).unwrap();
    let choice = &eligible.choices[1];
    let saved = serde_json::to_string(&choice.selection).unwrap();
    let selection = serde_json::from_str(&saved).unwrap();
    let installed = [InstalledPackage {
        model_sha256: choice.model_sha256.clone(),
        runtime_sha256: choice.runtime_sha256.clone(),
        path: "/unused".into(),
    }];
    let assert_refusal = |host, expected| {
        assert_eq!(
            catalog
                .admit_selected(|| host, &requirements, &installed, &selection, true)
                .unwrap_err(),
            expected
        );
    };
    assert_eq!(
        catalog
            .admit_selected(|| device(512), &requirements, &installed, &selection, true)
            .unwrap()
            .selection,
        selection
    );
    assert_eq!(
        catalog
            .admit_selected(|| device(512), &requirements, &[], &selection, true)
            .unwrap_err(),
        Refusal::SetupRequired
    );
    assert_eq!(
        catalog
            .admit_selected(
                || panic!("policy must run first"),
                &requirements,
                &installed,
                &selection,
                false
            )
            .unwrap_err(),
        Refusal::Privacy
    );

    let mut host = device(512);
    host.memory.available_bytes = Some(95 * GIB);
    assert_refusal(
        host,
        Refusal::Ineligible(RejectionReason::InsufficientMemory),
    );
    let mut host = device(512);
    host.memory.available_bytes = None;
    assert_refusal(host, Refusal::Host(AdmissionError::MemoryUnknown));
    let mut host = device(512);
    host.memory.supported_platform = false;
    assert_refusal(host, Refusal::Host(AdmissionError::UnsupportedPlatform));
    for pressure in [MemoryPressure::Warning, MemoryPressure::Critical] {
        let mut host = device(512);
        host.memory.pressure = Some(pressure);
        assert_refusal(host, Refusal::Host(AdmissionError::MemoryPressure));
    }

    let mut updated = manifest;
    updated["models"][4]["qualification"][0]["estimated_peak_bytes"] = json!(131 * GIB);
    let reopened = load(&updated).unwrap();
    assert_eq!(
        reopened
            .admit_selected(|| device(512), &requirements, &installed, &selection, true)
            .unwrap_err(),
        Refusal::SelectionChanged
    );
    assert_eq!(serde_json::to_string(&selection).unwrap(), saved);
}

#[test]
fn catalog_uses_exact_disk_and_context_footprint_bounds() {
    let mut manifest = fixture();
    add_qualification(&mut manifest);
    let catalog = load(&manifest).unwrap();
    let requirements = requirements();
    let mut host = device(512);
    let choice = catalog
        .recommend(&host, &requirements, &[])
        .unwrap()
        .choices
        .pop()
        .unwrap();
    let disk = choice.download_bytes + choice.staging_bytes + 2 * GIB;
    // Total RAM and disk remain unchanged while the available-memory estimate drops.
    host.available_disk_bytes = Some(disk);
    host.memory.available_bytes = Some(choice.estimated_peak_bytes + (512 * GIB).div_ceil(10));
    assert_eq!(
        catalog
            .recommend(&host, &requirements, &[])
            .unwrap()
            .choices
            .len(),
        1
    );

    host.available_disk_bytes = Some(disk - 1);
    let decision = catalog.recommend(&host, &requirements, &[]).unwrap();
    assert_eq!(
        decision.rejected[0].reason,
        RejectionReason::InsufficientDisk
    );
    host.available_disk_bytes = None;
    let decision = catalog.recommend(&host, &requirements, &[]).unwrap();
    assert_eq!(decision.rejected[0].reason, RejectionReason::DiskUnknown);
    host.available_disk_bytes = Some(disk);
    host.memory.available_bytes = host.memory.available_bytes.map(|n| n - 1);
    let decision = catalog.recommend(&host, &requirements, &[]).unwrap();
    assert_eq!(
        decision.rejected[0].reason,
        RejectionReason::InsufficientMemory
    );
}

#[test]
fn reference_reports_fail_one_byte_above_private_memory_targets() {
    for (ram, limit) in [(8, 5 * GIB / 2), (16, 5 * GIB), (24, 8 * GIB)] {
        let mut manifest = fixture();
        add_qualification(&mut manifest);
        let profile = &mut manifest["models"][0]["qualification"][0];
        profile["physical_bytes"] = json!(ram * GIB);
        profile["peak_private_bytes"] = json!(limit);
        profile["peak_shared_bytes"] = json!(GIB);
        profile["estimated_peak_bytes"] = json!(limit + 2 * GIB);
        assert!(load(&manifest).is_ok(), "{ram} GiB boundary");
        manifest["models"][0]["qualification"][0]["peak_private_bytes"] = json!(limit + 1);
        assert!(load(&manifest).is_err(), "{ram} GiB overflow");
    }
}

#[test]
fn recommends_nothing_for_the_unqualified_shipped_artifacts() {
    let catalog = Catalog::bundled().unwrap();
    let result = catalog
        .recommend(&device(512), &requirements(), &[])
        .unwrap();
    assert!(result.choices.is_empty());
    assert_eq!(result.rejected.len(), catalog.models().len());
    assert!(
        result
            .rejected
            .iter()
            .all(|row| row.reason == RejectionReason::MissingQualification)
    );
}

#[test]
fn refuses_missing_or_mismatched_report_and_runtime_identity() {
    for key in [
        "report_revision",
        "report_sha256",
        "configuration_sha256",
        "model_entrypoint",
        "runtime_sha256",
        "model_sha256",
        "redistribution",
    ] {
        let mut manifest = fixture();
        add_qualification(&mut manifest);
        manifest["models"][0]["qualification"][0][key] = json!("");
        assert!(load(&manifest).is_err(), "{key}");
    }
    let mut manifest = fixture();
    add_qualification(&mut manifest);
    manifest["models"][0]["files"][1]["sha256"] = json!("3".repeat(64));
    assert!(
        load(&manifest).is_err(),
        "a new package needs new qualification"
    );
}
