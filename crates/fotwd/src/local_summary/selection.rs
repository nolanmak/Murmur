//! Binding between the product engine and the provisioner's pinned cache.
use super::recommend::Requirements;
use super::{
    Artifact, RuntimeConfig,
    catalog::{Catalog, CatalogModel},
    probe, provision,
};
use fotw_summarize::local_model::{
    GIB, HardwareSnapshot, MemoryPressure, Preference, memory_budget,
};
use fotw_web::model_setup::{Fit, SummaryHost, SummaryPackage};
use std::path::Path;

const CONTEXT: usize = 16_384;
const OUTPUT: usize = 8_192;

pub(crate) fn installed(parent: &Path, id: &str) -> Option<RuntimeConfig> {
    let catalog = Catalog::bundled().ok()?;
    let model = catalog.model(id)?;
    let package = parent
        .join("local-summary-models")
        .join(provision::bundle_id(&catalog, model));
    let artifact = |directory: &Path, file: &super::catalog::CatalogFile| {
        let path = directory.join(&file.name);
        let metadata = std::fs::symlink_metadata(&path).ok()?;
        (metadata.is_file() && metadata.len() == file.bytes).then(|| Artifact {
            path,
            sha256: file.sha256.clone(),
        })
    };
    if !provision::has_receipt(&package, &catalog, model) {
        return None;
    }
    let runtime_files = catalog
        .runtime()
        .files
        .iter()
        .map(|file| artifact(&package.join("runtime"), file))
        .collect::<Option<Vec<_>>>()?;
    let mut files = model.files.iter().map(|file| artifact(&package, file));
    let first = files.next()??;
    Some(RuntimeConfig {
        ownership_directory: parent.join("local-summary-owner"),
        model_id: id.to_owned(),
        runtime_files,
        executable: "llama-server".to_owned(),
        model: first,
        model_shards: files.collect::<Option<_>>()?,
        context_tokens: CONTEXT,
        output_tokens: OUTPUT,
        threads: 1,
        load_timeout_seconds: model.deadlines.load_seconds,
        call_timeout_seconds: model.deadlines.call_seconds,
        job_timeout_seconds: model.deadlines.job_seconds,
    })
}

/// A coarse cold-load floor for weights plus native context and scratch. This
/// does not qualify the model's actual peak allocation.
fn required_memory(model: &CatalogModel) -> Option<u64> {
    Some(model.download_bytes()?.saturating_add(2 * GIB))
}

/// Fill in what the setup screen says about this Mac, by the same rules that
/// [`admit`] applies when a summary starts.
pub(crate) fn describe(
    catalog: &Catalog,
    parent: &Path,
    host: &probe::DeviceProfile,
    packages: &mut [SummaryPackage],
) -> SummaryHost {
    let budget = memory_budget(host.memory, None);
    // The largest budget this Mac could have, with nothing else running.
    let most = memory_budget(
        HardwareSnapshot {
            available_bytes: host.memory.physical_bytes,
            pressure: Some(MemoryPressure::Normal),
            ..host.memory
        },
        None,
    );
    for package in &mut *packages {
        package.installed = installed(parent, &package.model_id).is_some();
        package.context_tokens = CONTEXT;
        package.output_tokens = OUTPUT;
        let Some(required) = catalog.model(&package.model_id).and_then(required_memory) else {
            continue;
        };
        package.required_memory_bytes = required;
        package.fit = match (most, budget) {
            (Ok(most), _) if required > most.runtime_bytes => Fit::TooLarge,
            (_, Ok(now)) if required > now.runtime_bytes => Fit::NotNow,
            (_, Ok(_)) => match host.available_disk_bytes {
                _ if package.installed => Fit::Estimated,
                Some(free) if free < package.required_free_bytes => Fit::NoDiskSpace,
                Some(_) => Fit::Estimated,
                None => Fit::Unknown,
            },
            _ => Fit::Unknown,
        };
    }
    // The catalog's own rule: only a configuration with a passing quality
    // report can be recommended. No bundled model has one yet.
    let recommended = catalog
        .recommend(
            host,
            &Requirements {
                language: "en",
                input_tokens: 2_048,
                output_tokens: 512,
                preference: Preference::Balanced,
                memory_cap_bytes: None,
            },
            &[],
        )
        .ok()
        .and_then(|found| Some(found.choices.first()?.model_id.clone()));
    SummaryHost {
        physical_bytes: host.memory.physical_bytes,
        available_bytes: host.memory.available_bytes,
        budget_bytes: budget.ok().map(|budget| budget.runtime_bytes),
        disk_bytes: host.available_disk_bytes,
        macos_version: host.macos_version.clone(),
        refusal: budget.err().map(|error| error.to_string()),
        recommended,
    }
}

pub(crate) fn admit(config: &mut RuntimeConfig) -> Result<(), String> {
    let catalog = Catalog::bundled()?;
    let model = catalog
        .model(&config.model_id)
        .ok_or("Unknown local model")?;
    let profile = probe::probe(&config.ownership_directory);
    let budget = memory_budget(profile.memory, None).map_err(|error| error.to_string())?;
    let required = required_memory(model).ok_or("Invalid model size")?;
    if required > budget.runtime_bytes {
        return Err("Insufficient memory for the selected local model. Close other apps or choose a smaller model.".into());
    }
    config.threads = profile
        .performance_cpus
        .or(profile.logical_cpus)
        .unwrap_or(1)
        .clamp(1, 8) as usize;

    use std::os::unix::fs::DirBuilderExt;
    match std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&config.ownership_directory)
    {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(_) => Err("Could not create the local summary ownership directory".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{Engine, SETTINGS_KEY, resolve_engine};
    use fotw_secrets::{InMemoryKeyStore, KeyStore, Provider, SecretKey, SecretString};

    fn mac(physical: u64, available: u64, disk: u64) -> probe::DeviceProfile {
        probe::DeviceProfile {
            memory: HardwareSnapshot {
                supported_platform: true,
                physical_bytes: Some(physical * GIB),
                available_bytes: Some(available * GIB),
                owned_resident_bytes: 0,
                pressure: Some(MemoryPressure::Normal),
            },
            logical_cpus: Some(8),
            performance_cpus: Some(4),
            available_disk_bytes: Some(disk * GIB),
            hardware_model: Some("Mac0,0".into()),
            macos_version: Some("15.0".into()),
        }
    }

    #[test]
    fn the_setup_screen_labels_fit_from_this_macs_memory_and_never_recommends_an_unproven_model() {
        let root = tempfile::tempdir().unwrap();
        let catalog = Catalog::bundled().unwrap();
        let fits = |host: &probe::DeviceProfile| {
            let mut packages: Vec<_> = catalog
                .models()
                .iter()
                .map(|model| provision::download_plan(&catalog, &model.id, root.path()).unwrap())
                .collect();
            packages.sort_by_key(|package| package.download_bytes);
            let host = describe(&catalog, root.path(), host, &mut packages);
            assert_eq!(host.recommended, None, "no bundled model is qualified");
            assert!(packages.iter().all(|package| !package.installed));
            (host, packages.iter().map(|p| p.fit).collect::<Vec<_>>())
        };
        use Fit::{Estimated, NoDiskSpace, NotNow, TooLarge, Unknown};
        // 0.6 GB, 5 GB, 20 GB and 142 GB of weights.
        let (host, fit) = fits(&mac(8, 6, 500));
        assert_eq!(host.budget_bytes, Some(4 * GIB));
        assert_eq!(fit, [Estimated, TooLarge, TooLarge, TooLarge]);
        assert_eq!(
            fits(&mac(24, 6, 500)).1,
            [Estimated, NotNow, TooLarge, TooLarge]
        );
        // Nothing stops at a laptop's size.
        assert_eq!(fits(&mac(512, 400, 500)).1, [Estimated; 4]);
        assert_eq!(
            fits(&mac(512, 400, 30)).1,
            [Estimated, Estimated, Estimated, NoDiskSpace]
        );
        let mut busy = mac(24, 20, 500);
        busy.memory.pressure = Some(MemoryPressure::Warning);
        let (host, fit) = fits(&busy);
        assert!(host.refusal.is_some() && host.budget_bytes.is_none());
        assert_eq!(fit, [Unknown, Unknown, TooLarge, TooLarge]);
    }

    #[test]
    fn only_the_selected_pinned_package_can_route_local_only_to_a_runtime() {
        let root = tempfile::tempdir().unwrap();
        let catalog = Catalog::bundled().unwrap();
        let model = catalog.model("qwen3-06b-q8-0").unwrap();
        let package = root
            .path()
            .join("local-summary-models")
            .join(provision::bundle_id(&catalog, model));
        let runtime = package.join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        // Sparse files exercise package resolution. Launch verifies the bytes,
        // so these fixtures could never execute as the catalog runtime.
        for (directory, files) in [
            (&package, &model.files),
            (&runtime, &catalog.runtime().files),
        ] {
            for file in files {
                std::fs::File::create(directory.join(&file.name))
                    .unwrap()
                    .set_len(file.bytes)
                    .unwrap();
            }
        }
        let receipt = serde_json::json!({
            "version": 1,
            "bundle": provision::bundle_id(&catalog, model),
            "model_sha256": model.package_sha256(),
            "runtime_sha256": catalog.runtime().archive_sha256,
            "catalog_revision": catalog.revision(),
        });
        std::fs::write(package.join("installed.json"), receipt.to_string()).unwrap();

        let mut db = fotw_store::Db::open(
            root.path().join("fixture.db"),
            &fotw_store::DbKey::from_bytes([7; 32]),
        )
        .unwrap();
        let store = InMemoryKeyStore::new();
        store
            .set(
                SecretKey::ApiKey(Provider::Anthropic),
                &SecretString::new("sk-ant-fixture"),
            )
            .unwrap();
        for id in ["https://localhost:11434", "qwen3:cloud", model.id.as_str()] {
            db.put_setting(
                SETTINGS_KEY,
                &serde_json::json!({
                    "policy": "local_only",
                    "local_model": id,
                    "cli_enabled": true,
                    "acknowledged_egress": true,
                    "binary": "/bin/echo",
                })
                .to_string(),
            )
            .unwrap();
            match resolve_engine(&store, &db) {
                Some(Engine::Local(local)) => {
                    assert_eq!(id, model.id);
                    assert_eq!(local.config().model_id, model.id);
                    assert_eq!(local.config().model.sha256, model.files[0].sha256);
                }
                None => assert_ne!(id, model.id),
                Some(engine) => panic!("Local-only selected {engine:?}"),
            }
        }

        let weights = package.join(&model.files[0].name);
        let other = package.join("other.gguf");
        std::fs::rename(&weights, &other).unwrap();
        std::os::unix::fs::symlink(other, weights).unwrap();
        assert!(resolve_engine(&store, &db).is_none());
    }
}
