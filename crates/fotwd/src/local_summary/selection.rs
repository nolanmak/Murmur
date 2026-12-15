//! Binding between the product engine and the provisioner's pinned cache.
use super::{Artifact, RuntimeConfig, catalog::Catalog, probe, provision};
use fotw_summarize::local_model::{GIB, memory_budget};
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
        load_timeout_seconds: 300,
        call_timeout_seconds: 300,
    })
}

pub(crate) fn admit(config: &mut RuntimeConfig) -> Result<(), String> {
    let catalog = Catalog::bundled()?;
    let model = catalog
        .model(&config.model_id)
        .ok_or("Unknown local model")?;
    let profile = probe::probe(&config.ownership_directory);
    let budget = memory_budget(profile.memory, None).map_err(|error| error.to_string())?;
    // A coarse cold-load floor for weights plus native context and scratch.
    // This does not qualify the model's actual peak allocation.
    let required = model
        .download_bytes()
        .ok_or("Invalid model size")?
        .saturating_add(2 * GIB);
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
