//! Explicit public-artifact setup without a meeting library, credentials or
//! microphone. Installation does not qualify a model or enable local summaries.
#[cfg(unix)]
#[tokio::main]
async fn main() -> Result<(), String> {
    use fotwd::local_summary::{catalog::Catalog, provision};
    let mut args = std::env::args_os().skip(1);
    let usage = "usage: local_summary_install <plan|download> MODEL_ID OWNED_DESTINATION";
    let action = args.next().ok_or(usage)?;
    if action != "plan" && action != "download" {
        return Err(usage.into());
    }
    let id = args
        .next()
        .and_then(|v| v.into_string().ok())
        .ok_or(usage)?;
    let parent = std::path::absolute(args.next().ok_or(usage)?)
        .map_err(|_| "cannot resolve requested destination")?;
    if args.next().is_some() {
        return Err("unexpected arguments".into());
    }
    let catalog = std::sync::Arc::new(Catalog::bundled()?);
    let plan = provision::download_plan(&catalog, &id, &parent)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&plan).map_err(|_| "cannot describe requested package")?
    );
    if action == "plan" {
        return Ok(());
    }
    eprintln!("Type download to provision this package.");
    let mut confirmation = String::new();
    std::io::stdin()
        .read_line(&mut confirmation)
        .map_err(|_| "cannot read download confirmation")?;
    if confirmation.trim() != "download" {
        return Err("download cancelled".into());
    }
    std::fs::create_dir_all(&parent).map_err(|_| "cannot create requested destination")?;
    let mut last = None;
    let mut tick = std::time::Instant::now();
    let job = provision::begin(catalog, id, parent, move |p| {
        if last != Some(p.phase) || tick.elapsed() >= std::time::Duration::from_secs(1) {
            eprintln!("{:?}: {} / {} bytes", p.phase, p.completed, p.total);
            last = Some(p.phase);
            tick = std::time::Instant::now();
        }
    })?;
    let path = job.wait().await?;
    println!(
        "{}",
        serde_json::json!({"installed_artifact_directory":path,"quality_qualified":false,"product_local_summaries_enabled":false})
    );
    Ok(())
}
#[cfg(not(unix))]
fn main() {
    eprintln!("local summary provisioning requires supported macOS");
}
