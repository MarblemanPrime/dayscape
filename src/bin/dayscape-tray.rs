#![forbid(unsafe_code)]

use anyhow::Result;
use std::env;
use std::process::ExitCode;

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("Error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode> {
    let mut opportunistic = false;

    for arg in env::args().skip(1) {
        match arg.as_str() {
            "--opportunistic" => opportunistic = true,
            "-h" | "--help" => {
                println!(
                    "Dayscape headless system tray daemon\n\n\
                     Usage:\n  dayscape-tray [--opportunistic]\n\n\
                     Options:\n  \
                       --opportunistic  Exit silently if no StatusNotifierItem tray host is available\n  \
                       -h, --help       Print help\n  \
                       -V, --version    Print version"
                );
                return Ok(ExitCode::SUCCESS);
            }
            "-V" | "--version" => {
                println!("dayscape-tray {}", env!("CARGO_PKG_VERSION"));
                return Ok(ExitCode::SUCCESS);
            }
            other => {
                eprintln!("Unknown option: {other}\nRun `dayscape-tray --help` for usage.");
                return Ok(ExitCode::from(2));
            }
        }
    }

    dayscape::daemon::run_daemon(!opportunistic)?;
    Ok(ExitCode::SUCCESS)
}
