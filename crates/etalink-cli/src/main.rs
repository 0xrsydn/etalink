//! Command-line client for the private Etalink prototype.
//!
//! Scope of this task (C2): the real command surface, credential handling,
//! safe local file selection, private publish, private download, inspection, and
//! deletion. Rules this binary keeps:
//!
//! - The bearer secret comes from `ETALINK_TOKEN` or `--token-file`, never from
//!   a command-line argument, and is never printed: no output, error, or log
//!   line contains it, and no response header is ever read or shown.
//! - Local paths appear in diagnostics only under `--verbose`.
//! - A malformed command line is rendered here rather than by clap, because
//!   clap's message repeats the offending argument verbatim; see [`usage`].
//! - Link sharing is not implemented in this build. `--share` and
//!   `--visibility link` fail with the typed `unsupported` error, exit code `3`,
//!   and no side effect — never a fake success, never a URL. Public links
//!   (`publish --public`, `make-public`) print only a URL the server returned
//!   for the requested version, after checking it.
//! - Unfinished uploads are never finalized, and an upload whose stored digest
//!   or length disagrees with what was sent is reported as a failure.
//!
//! Exit codes: `0` success, `1` internal error, `2` usage error, `3`
//! unsupported, `4` request rejected. The JSON error code distinguishes the
//! rejections; see `docs/API_CONTRACT.md` section 8.

mod capabilities;
mod check;
mod cli;
mod client;
mod credential;
mod delete;
mod diagnostics;
mod download;
mod duration;
mod failure;
mod inspect;
mod list;
mod manifest;
mod mcp;
mod publish;
mod report;
mod retain;
mod safe_fs;
mod selection;
mod settings;
mod setup;
mod usage;
mod views;
mod visibility;

use std::process::ExitCode;

use clap::Parser;

use etalink_core::WIRE_SCHEMA_VERSION;

use cli::{Cli, Command};
use diagnostics::Diagnostics;
use failure::{CliError, exit};
use publish::Signals;
use report::{VersionInfo, finish};

/// Last-resort error line, used only if the envelope cannot be serialized.
const FALLBACK_ERROR_JSON: &str =
    r#"{"schemaVersion":1,"error":{"code":"internal","message":"internal error"}}"#;

#[tokio::main]
async fn main() -> ExitCode {
    // Parsing precedes everything else, including the runtime's async work, so a
    // usage error never touches the network, the credential, or the filesystem.
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => return usage::handle(error),
    };
    if cli.json && matches!(cli.command, Command::Mcp(_)) {
        return usage::conflict("--json does not apply to mcp: stdout carries the MCP protocol");
    }
    if cli.json && matches!(&cli.command, Command::Setup(args) if args.print) {
        return usage::conflict("--json does not apply to setup --print: stdout carries the skill");
    }
    match run(&cli).await {
        Ok(()) => ExitCode::from(exit::SUCCESS),
        Err(error) => {
            report(&cli, &error);
            ExitCode::from(error.exit_code())
        }
    }
}

/// Dispatches one parsed command and prints its report.
///
/// Each command's `execute` returns a report and prints nothing; the report is
/// rendered here, so another front end can run the same commands.
async fn run(cli: &Cli) -> Result<(), CliError> {
    let diagnostics = Diagnostics::new(cli.verbose, cli.json);
    let json = cli.json;
    match &cli.command {
        Command::Version => report::emit(
            json,
            &VersionInfo {
                name: "etalink",
                version: env!("CARGO_PKG_VERSION"),
                api_schema_version: WIRE_SCHEMA_VERSION,
            },
        ),
        Command::Publish(args) => {
            let settings = settings::resolve(cli)?;
            let executed =
                publish::execute(args, &settings, diagnostics, None, Signals::new()).await;
            finish(json, executed)
        }
        Command::List(args) => {
            let settings = settings::resolve(cli)?;
            finish(json, list::execute(args, &settings, diagnostics).await)
        }
        Command::Inspect(args) => {
            let settings = settings::resolve(cli)?;
            finish(json, inspect::execute(args, &settings, diagnostics).await)
        }
        Command::Views(args) => {
            let settings = settings::resolve(cli)?;
            finish(json, views::execute(args, &settings, diagnostics).await)
        }
        Command::Download(args) => {
            let settings = settings::resolve(cli)?;
            finish(json, download::execute(args, &settings, diagnostics).await)
        }
        Command::Delete(args) => {
            let settings = settings::resolve(cli)?;
            finish(json, delete::execute(args, &settings, diagnostics).await)
        }
        Command::MakePublic(args) => {
            let settings = settings::resolve(cli)?;
            finish(
                json,
                visibility::make_public(args, &settings, diagnostics).await,
            )
        }
        Command::MakePrivate(args) => {
            let settings = settings::resolve(cli)?;
            finish(
                json,
                visibility::make_private(args, &settings, diagnostics).await,
            )
        }
        Command::Retain(args) => {
            let settings = settings::resolve(cli)?;
            finish(json, retain::execute(args, &settings, diagnostics).await)
        }
        Command::Capabilities => {
            let settings = settings::resolve(cli)?;
            finish(json, capabilities::execute(&settings, diagnostics).await)
        }
        Command::Check(args) => {
            // A local check needs no endpoint; only --server reads one.
            let settings = if args.server {
                Some(settings::resolve(cli)?)
            } else {
                None
            };
            finish(
                json,
                check::execute(args, settings.as_ref(), diagnostics, None).await,
            )
        }
        Command::Mcp(args) => mcp::serve(cli, args).await,
        Command::Setup(args) if args.print => {
            print!("{}", setup::SKILL);
            Ok(())
        }
        Command::Setup(args) => finish(
            json,
            setup::execute(args, &setup::Environment::from_process(), diagnostics),
        ),
    }
}

/// Writes one failure to stderr: the shared envelope under `--json`, a single
/// readable line otherwise.
fn report(cli: &Cli, error: &CliError) {
    if cli.json {
        let envelope = error.envelope();
        let text =
            serde_json::to_string(&envelope).unwrap_or_else(|_| FALLBACK_ERROR_JSON.to_owned());
        eprintln!("{text}");
    } else {
        eprintln!("etalink: {}: {}", error.code(), error.detail());
    }
}
