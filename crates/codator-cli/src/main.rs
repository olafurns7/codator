//! The Codator CLI.

mod app;
mod cli;
mod daemon;
mod doctor;
mod signals;
mod status;
mod table;

use std::process::ExitCode;

fn main() -> ExitCode {
    let args = cli::invocation_args(std::env::args_os());
    let invocation = match cli::parse(&args) {
        Ok(invocation) => invocation,
        Err(err) => {
            eprintln!("codator: invalid command: {err}\n\n{}", cli::USAGE);
            return ExitCode::from(2);
        }
    };
    match app::execute(invocation) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("codator: {err}");
            ExitCode::FAILURE
        }
    }
}
