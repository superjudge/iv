use std::process::ExitCode;

use clap::Parser;

use iv::cli::{CliArgs, spawn_detached_if_needed};

fn main() -> ExitCode {
    let args = CliArgs::parse();
    match spawn_detached_if_needed(&args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("iv: failed to launch detached process: {err}");
            ExitCode::FAILURE
        }
    }
}
