use std::path::PathBuf;
use std::process::ExitCode;

use release_pinner_service::config::Config;

const DEFAULT_CONFIG: &str = "/etc/release-pinner/config.yaml";

fn main() -> ExitCode {
    let path = std::env::args_os()
        .nth(1)
        .map_or_else(|| PathBuf::from(DEFAULT_CONFIG), PathBuf::from);
    match Config::load(&path) {
        Ok(config) => {
            eprintln!(
                "{}: {} package rule(s) are valid; the server is not implemented yet",
                path.display(),
                config.packages.len()
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{}: invalid configuration: {error}", path.display());
            ExitCode::FAILURE
        }
    }
}
