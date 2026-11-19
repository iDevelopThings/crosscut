//! Wires the service to its concrete adapters and owns the daemon process lifetime.

use std::process::ExitCode;

fn main() -> ExitCode {
    eprintln!("The Crosscut daemon is scaffolded. See plan.md for implementation status.");
    ExitCode::FAILURE
}
