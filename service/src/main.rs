use std::path::PathBuf;
use std::process::ExitCode;

use release_pinner_service::config::Config;

const DEFAULT_CONFIG: &str = "/etc/release-pinner/config.yaml";
const USAGE: &str = "usage: release-pinner-service [--check] [CONFIG]";

/// Runs the service with the configuration at CONFIG, or only checks it with
/// `--check`.
#[tokio::main]
async fn main() -> ExitCode {
    let mut check = false;
    let mut path = None;
    for arg in std::env::args_os().skip(1) {
        if arg == "--check" {
            check = true;
        } else if path.is_none() && !arg.to_string_lossy().starts_with('-') {
            path = Some(PathBuf::from(arg));
        } else {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    }
    let path = path.unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG));
    let config = match Config::load(&path) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("{}: invalid configuration: {error}", path.display());
            return ExitCode::FAILURE;
        }
    };
    if check {
        eprintln!(
            "{}: {} package rule(s) are valid",
            path.display(),
            config.packages.len()
        );
        for rule in &config.packages {
            if let Some(repository) = &rule.repository {
                eprintln!(
                    "{}: repository {repository} is looked up on GitHub when the service starts",
                    rule.name
                );
            }
        }
        return ExitCode::SUCCESS;
    }
    match release_pinner_service::server::run(config).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
