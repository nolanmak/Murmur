//! nolanmak/murmur-deprecated#101: the real `SpeechdBackend` against FlyOnTheWall's model-free
//! fake helper (`fotw-speechd-fake`, from `crates/fotw-speechd-client`).
//! No model, Swift, microphone or network: the fake is built offline from the
//! workspace source, with the workspace lockfile.
use murmur::local_parakeet::{Endpoint, Service, SpeechdBackend};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU8;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

fn fake_helper() -> PathBuf {
    static FAKE: OnceLock<PathBuf> = OnceLock::new();
    FAKE.get_or_init(build_fake).clone()
}

fn build_fake() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    // The fake helper lives beside this crate in the workspace.
    let client = root.join("../fotw-speechd-client");
    let fake_source = client.join("src/bin/fotw-speechd-fake.rs");
    assert!(fake_source.is_file(), "the workspace's fake speech helper");
    let target =
        std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
    let package = target.join("speechd-fake");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(
        package.join("Cargo.toml"),
        format!(
            r#"[package]
name = "speechd-fake"
version = "0.0.0"
edition = "2024"
publish = false

[workspace]

[dependencies]
fotw-speechd-client = {{ path = {client:?} }}
serde_json = "1"

[[bin]]
name = "fotw-speechd-fake"
path = {fake_source:?}
"#
        ),
    )
    .unwrap();
    // The workspace lockfile resolves every dependency the fake has, offline.
    std::fs::copy(root.join("../../Cargo.lock"), package.join("Cargo.lock")).unwrap();
    let status = std::process::Command::new(&cargo)
        .args([
            "build",
            "--offline",
            "--quiet",
            "--bin",
            "fotw-speechd-fake",
        ])
        .arg("--manifest-path")
        .arg(package.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(package.join("target"))
        .status()
        .expect("cargo build");
    assert!(status.success(), "building the fake helper failed");
    package.join("target/debug/fotw-speechd-fake")
}

fn endpoint(models: &Path) -> Endpoint {
    let config = fotw_speechd_client::SpeechdConfig::new(fake_helper(), models);
    let backend = SpeechdBackend::new(Ok(config), "fake-batch", Some("fake-vad"));
    Endpoint::new(Arc::new(Service::new(Arc::new(backend)).unwrap()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_helper_gates_trims_and_transcribes_one_batch_per_utterance() {
    let models = tempfile::tempdir().unwrap();
    let endpoint = endpoint(models.path());
    let ready = endpoint
        .prepare("en", Duration::from_secs(10))
        .await
        .expect("fake engines load and warm");

    // 1 s of quiet, 0.5 s of "speech" (|x| >= 16384 is speech to fake-vad),
    // then 1 s of digital zero.
    let mut pcm = vec![0i16; 16_000];
    pcm.extend(std::iter::repeat_n(20_000i16, 8_000));
    pcm.extend(std::iter::repeat_n(0i16, 16_000));
    let text = ready
        .transcribe(&pcm, Arc::new(AtomicU8::new(0)), Duration::from_secs(20))
        .await
        .unwrap();
    let samples: usize = text
        .strip_prefix("samples=")
        .unwrap_or_else(|| panic!("one batch final: {text:?}"))
        .parse()
        .unwrap();
    assert!(
        samples >= 8_000 && samples < pcm.len(),
        "only the speech and its padding reach the recognizer: {samples} of {}",
        pcm.len()
    );

    // Not speech to the gate: no batch stream at all, so no 2.5 s fake-batch
    // wait, and nothing to type.
    let started = Instant::now();
    let quiet = vec![100i16; 32_000];
    let text = ready
        .transcribe(&quiet, Arc::new(AtomicU8::new(0)), Duration::from_secs(20))
        .await
        .unwrap();
    assert_eq!(text, "");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_helper_that_lacks_the_engine_is_refused_before_recording() {
    let models = tempfile::tempdir().unwrap();
    let config = fotw_speechd_client::SpeechdConfig::new(fake_helper(), models.path());
    let backend = SpeechdBackend::new(Ok(config), "parakeet-unified", Some("silero-vad"));
    let endpoint = Endpoint::new(Arc::new(Service::new(Arc::new(backend)).unwrap()));
    let error = endpoint
        .prepare("en", Duration::from_secs(10))
        .await
        .unwrap_err();
    assert!(error.contains("does not offer parakeet-unified"), "{error}");
}

#[tokio::test]
async fn a_build_without_the_helper_explains_how_to_get_it() {
    let backend = SpeechdBackend::new(Err("no helper in this build".into()), "x", None);
    let endpoint = Endpoint::new(Arc::new(Service::new(Arc::new(backend)).unwrap()));
    let error = endpoint
        .prepare("en", Duration::from_secs(2))
        .await
        .unwrap_err();
    assert!(error.contains("no helper in this build"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_model_installed_while_the_helper_runs_loads_without_a_restart() {
    // Installed from the CLI (another process) after the app's helper
    // started: the helper's startup capabilities still say "not installed",
    // so the load must ask the helper, which reads the models on disk.
    let models = tempfile::tempdir().unwrap();
    let config = fotw_speechd_client::SpeechdConfig::new(fake_helper(), models.path())
        .arg("--fake-engines")
        .arg("--pinned")
        .arg("parakeet-unified@r1");
    let backend = SpeechdBackend::new(Ok(config), "parakeet-unified", Some("fake-vad"));
    let service = Service::new(Arc::new(backend)).unwrap();
    let missing = service.ready(Duration::from_secs(10)).await.unwrap_err();
    assert!(missing.contains("not installed"), "{missing}");
    std::fs::create_dir_all(models.path().join("parakeet-unified/r1")).unwrap();
    let binding = service
        .ready(Duration::from_secs(10))
        .await
        .expect("the running helper loads the newly installed model");
    assert_eq!(binding.revision, "r1");
}

/// Unmounting dictation from a host app (docs/specs/MURMUR_MERGE.md D6):
/// the helper process stops, which frees every model it held, and a later
/// mount loads them again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn releasing_stops_the_helper_and_a_later_use_starts_it_again() {
    let models = tempfile::tempdir().unwrap();
    let config = fotw_speechd_client::SpeechdConfig::new(fake_helper(), models.path());
    let helper = murmur::speechd::Helper::new(Ok(config));
    let backend = SpeechdBackend::with_helper(helper.clone(), "fake-batch", Some("fake-vad"));
    let service = Arc::new(Service::new(Arc::new(backend)).unwrap());
    let endpoint = Endpoint::new(service.clone());
    endpoint
        .prepare("en", Duration::from_secs(10))
        .await
        .expect("fake engines load and warm");
    let pid = |helper: &murmur::speechd::Helper| helper.running().and_then(|c| c.helper_pid());
    let first = pid(&helper).expect("a helper is running");
    assert!(service.state().is_some(), "the load is remembered");

    murmur::speechd::release(None, Some(&service), Some(&helper)).await;

    assert!(helper.running().is_none(), "the helper process is stopped");
    assert!(service.state().is_none(), "the load is forgotten");

    // Work that outlives the mount (a model install finishing late, a
    // warm-up) must not bring the helper back while nothing is mounted.
    service.warm();
    assert!(
        helper.client().await.is_err(),
        "a released helper stays down"
    );
    assert!(
        endpoint
            .prepare("en", Duration::from_secs(2))
            .await
            .is_err(),
        "and nothing loads into it"
    );
    assert!(helper.running().is_none());

    helper.revive();
    service.forget();
    endpoint
        .prepare("en", Duration::from_secs(10))
        .await
        .expect("a later mount loads the engines again");
    let second = pid(&helper).expect("a helper is running again");
    assert_ne!(second, first, "in a new helper process");
}

/// The unmount's release runs on its own thread. A mount that follows waits
/// for it, so the old mount's cleanup cannot stop the new mount's helper.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_mount_waits_for_the_last_ones_release() {
    let models = tempfile::tempdir().unwrap();
    let config = fotw_speechd_client::SpeechdConfig::new(fake_helper(), models.path());
    let helper = murmur::speechd::Helper::new(Ok(config));
    let first = helper.client().await.expect("the fake helper starts");
    let first = first.helper_pid().expect("it has a pid");

    murmur::speechd::release_detached(None, None, Some(helper.clone()));
    let again = helper.clone();
    tokio::task::spawn_blocking(move || {
        murmur::speechd::wait_for_release();
        again.revive();
    })
    .await
    .unwrap();

    let second = helper.client().await.expect("the next mount starts one");
    assert_ne!(second.helper_pid(), Some(first));
    // Nothing is left over to stop it.
    murmur::speechd::wait_for_release();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        helper.running().and_then(|c| c.helper_pid()),
        second.helper_pid(),
        "the new mount's helper is still the one running"
    );
}
