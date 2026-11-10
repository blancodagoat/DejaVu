//! Probe modes for the stage 4 spikes and fixtures.

/// Handles this module's probe commands; none exist yet.
pub fn run(_args: &[String]) -> std::process::ExitCode {
    eprintln!("unknown command");
    std::process::ExitCode::from(2)
}
