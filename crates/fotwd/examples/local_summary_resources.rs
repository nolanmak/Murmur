//! Content-free device probe and offline recommendation preview.
#[cfg(unix)]
fn main() -> Result<(), String> {
    use fotw_summarize::local_model::{Preference, RejectionReason};
    use fotwd::local_summary::{catalog::Catalog, probe::probe, recommend::Requirements};

    let usage = "usage: local_summary_resources INSTALLATION_DIRECTORY [LANGUAGE INPUT_TOKENS OUTPUT_TOKENS]";
    let mut args = std::env::args_os().skip(1);
    let installation = args.next().ok_or(usage)?;
    let result = probe(std::path::Path::new(&installation));
    let mut output = serde_json::json!({
        "supported_platform":result.memory.supported_platform,
        "physical_memory_bytes":result.memory.physical_bytes,
        "available_memory_estimate_bytes":result.memory.available_bytes,
        "memory_pressure":result.memory.pressure,
        "logical_cpus":result.logical_cpus,
        "performance_cpus":result.performance_cpus,
        "available_disk_bytes":result.available_disk_bytes,
        "macos_version":result.macos_version,
        "hardware_model":result.hardware_model,
        "model_or_hardware_qualification":false
    });
    if let Some(language) = args.next() {
        let mut tokens = || {
            args.next()
                .and_then(|arg| arg.to_str()?.parse::<usize>().ok())
                .filter(|tokens| *tokens > 0)
                .ok_or(usage)
        };
        let requirements = Requirements {
            language: language.to_str().ok_or(usage)?,
            input_tokens: tokens()?,
            output_tokens: tokens()?,
            preference: Preference::Balanced,
            memory_cap_bytes: None,
        };
        if args.next().is_some() {
            return Err(usage.into());
        }
        output["catalog"] = match Catalog::bundled()?.recommend(&result, &requirements, &[]) {
            Ok(ranked) => {
                let message = ranked.choices.is_empty().then(|| {
                    if ranked.rejected.iter().all(|row| row.reason == RejectionReason::MissingQualification) {
                        "No local model has a passing qualification report in this catalog."
                    } else {
                        "No qualified local configuration fits. Check the refusal reasons and retry when resources are available or with a smaller context."
                    }
                });
                let recommended = ranked.choices.first().map(|choice| &choice.selection.id);
                serde_json::json!({"recommended": recommended, "result": ranked, "message": message})
            }
            Err(error) => serde_json::json!({"message": error.to_string()}),
        };
    }
    println!("{output}");
    Ok(())
}
#[cfg(not(unix))]
fn main() {
    eprintln!("local summary resource probing requires a supported Mac");
}
