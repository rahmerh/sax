use std::process;

use clap::Parser;

use crate::cli::Cli;
use crate::util::terminal::escape_control_chars;

mod archive;
mod cli;
mod extract;
mod prefs;
mod progress;
mod rar;
mod theme;
mod util;

fn main() {
    let cli = Cli::parse();

    if let Err(err) = cli.run() {
        eprintln!("{}", escape_control_chars(&err.to_string()));

        process::exit(1);
    }
}
