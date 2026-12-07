//! `heimdall`: command-line tools for Heimdall contributors.
//!
//! Upload the geostationary images a ground station receives, follow how they're processed, and list
//! the satellites a Heimdall server accepts. Exit status: 0 ok, 1 error / rejected / failed,
//! 2 bad options, 3 held for review.

mod api;
mod cli;
mod commands;
mod config;
mod error;
mod metadata;
mod satdump;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() -> std::process::ExitCode {
    std::process::ExitCode::from(commands::run(std::env::args_os().collect()))
}
