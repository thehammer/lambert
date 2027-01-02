//! The command line of [`lambert_core::replay`], which says how the facts files
//! are made.
//!
//! ```sh
//! cargo run -p lambert-core --example replay -- <root> <facts-dir> [--goal <node_id>] [--json]
//! ```
//!
//! Exits 0 when the run finishes, whatever it found.

use std::path::PathBuf;
use std::process::ExitCode;

use lambert_core::replay::run;

const USAGE: &str = "usage: replay <root> <facts-dir> [--goal <node_id>] [--json]";

fn main() -> ExitCode {
    match report() {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(why) => {
            eprintln!("{why}");
            ExitCode::FAILURE
        }
    }
}

fn report() -> Result<String, String> {
    let mut folders: Vec<PathBuf> = Vec::new();
    let mut goal = None;
    let mut json = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => json = true,
            "--goal" => goal = Some(args.next().ok_or(USAGE)?),
            flag if flag.starts_with("--") => return Err(USAGE.to_string()),
            _ => folders.push(arg.into()),
        }
    }
    let [root, facts] = folders.as_slice() else {
        return Err(USAGE.to_string());
    };
    let replay = run(root, facts, goal.as_deref()).map_err(|e| e.to_string())?;
    if json {
        serde_json::to_string_pretty(&replay).map_err(|e| e.to_string())
    } else {
        Ok(replay.to_text())
    }
}
