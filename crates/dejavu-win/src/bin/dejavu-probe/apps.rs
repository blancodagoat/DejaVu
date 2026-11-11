//! Probe modes for the stage 4b per-app audio spikes. Filled in by P1a onward.

use std::process::ExitCode;

/// Handles this module's probe commands.
pub fn run(args: &[String]) -> ExitCode {
    eprintln!("unknown apps command: {:?}", args.first());
    ExitCode::from(2)
}
