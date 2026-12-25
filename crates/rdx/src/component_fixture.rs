use rdx::component::{ensure_fixture, Component};
use serde::Serialize;
use std::{env, io, process::ExitCode};

#[derive(Serialize)]
struct Success<'a> {
    schema_version: u8,
    ok: bool,
    component: &'a str,
    outcome: rdx::component::EnsureOutcome,
    archive_source: rdx::component::ArchiveSource,
    tree_sha256: String,
}

#[derive(Serialize)]
struct Failure<'a> {
    schema_version: u8,
    ok: bool,
    component: &'a str,
    error: &'static str,
}

fn write_json(value: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(io::stdout().lock(), value)?;
    println!();
    Ok(())
}

fn main() -> ExitCode {
    let arguments = env::args().skip(1).collect::<Vec<_>>();
    let (component, name) = match arguments.as_slice() {
        [value] if value == "host" => (Component::Host, "host"),
        _ => return ExitCode::from(2),
    };
    match ensure_fixture(component) {
        Ok(result) => {
            let response = Success {
                schema_version: 1,
                ok: true,
                component: name,
                outcome: result.outcome,
                archive_source: result.archive_source,
                tree_sha256: result
                    .tree_sha256
                    .expect("fixture installs always have a tree pin"),
            };
            if write_json(&response).is_ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            // The reason, for a verifier that checks what a refusal tells the person.
            eprintln!("{error}");
            let response = Failure {
                schema_version: 1,
                ok: false,
                component: name,
                error: rdx::component::fixture_error_code(&error),
            };
            let _ = write_json(&response);
            ExitCode::FAILURE
        }
    }
}
