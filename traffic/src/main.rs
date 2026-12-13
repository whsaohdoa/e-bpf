#![forbid(unsafe_code)]

use clap::Parser;

#[derive(Parser)]
#[command(version, about = "Local traffic development tool")]
struct Cli {}

fn main() {
    Cli::parse();
}
