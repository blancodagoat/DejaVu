//! Probe modes for the stage 4b per-app audio tests and spikes.
//!
//! `apps blip <hz> <on_ms> <gap_ms>`: a session that plays, goes silent and plays again.
//! It renders a sine (`TONE_PEAK_DUAL`) through shared-mode WASAPI on the default output
//! for `on_ms`, stops and releases the stream for `gap_ms`, then plays `on_ms` again
//! (each at most 3000 ms). It prints `playing` once, when the first stream runs.

use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use dejavu_win::testutil;

/// Handles this module's probe commands; `args[0]` is the mode word (`apps`).
pub fn run(args: &[String]) -> ExitCode {
    let args = args.get(1..).unwrap_or_default();
    match args.first().map(String::as_str) {
        Some("blip") => blip(&args[1..]),
        other => {
            eprintln!("unknown apps command: {other:?}");
            ExitCode::from(2)
        }
    }
}

fn blip(args: &[String]) -> ExitCode {
    let nums: Vec<u64> = args.iter().filter_map(|a| a.parse().ok()).collect();
    let [hz, on, gap] = nums[..] else {
        eprintln!("usage: apps blip <hz> <on_ms> <gap_ms>");
        return ExitCode::from(2);
    };
    let (on, gap) = (on.min(3000), gap.min(3000));
    let _com = dejavu_win::com::ComGuard::mta();
    let stop = AtomicBool::new(false);
    let leg = [testutil::SineLeg {
        device: None,
        until: Some(Duration::from_millis(on)),
    }];
    let mut first = true;
    for round in 0..2 {
        let r = testutil::render_sine(
            &leg,
            hz as f64,
            testutil::TONE_PEAK_DUAL,
            Duration::ZERO,
            &stop,
            &mut || {
                if first {
                    first = false;
                    use std::io::Write;
                    println!("playing");
                    let _ = std::io::stdout().flush();
                }
            },
        );
        if let Err(e) = r {
            eprintln!("blip: {e}");
            return ExitCode::from(1);
        }
        if round == 0 {
            std::thread::sleep(Duration::from_millis(gap));
        }
    }
    ExitCode::SUCCESS
}
