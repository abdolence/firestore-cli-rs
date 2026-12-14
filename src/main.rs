mod args;
mod browse;
mod codegen;
mod collection_tree;
mod connection;
mod databases;
mod describe;
mod errors;
mod export;
mod field_path;
mod import;
mod index_command;
mod index_file;
mod meta;
mod render;
mod repl;
mod script;
mod session;
mod tokens;
mod walk;

use args::{CliArgs, CliCommand, SqlArgs};
use clap::Parser;
use connection::{Connection, DatabaseId, ProjectId, Reached};
use errors::{FileAccess, FsqError, FsqResult};
use meta::Switch;
use render::{ExpandedMode, Output, OutputFormat};
use session::{Interaction, Session, Settings};
use std::io::{IsTerminal, Read};
use std::process::ExitCode;

/// The exit code of a run that Ctrl-C stopped, as a shell reports a process that SIGINT ended.
const INTERRUPTED_EXIT_CODE: u8 = 130;

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("off"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

#[tokio::main]
async fn main() -> ExitCode {
    init_tracing();
    match run(CliArgs::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(FsqError::Interrupted) => ExitCode::from(INTERRUPTED_EXIT_CODE),
        Err(error) if error.is_broken_pipe() => ExitCode::SUCCESS,
        Err(error) => {
            Output::detect().report(&error);
            ExitCode::FAILURE
        }
    }
}

async fn run(args: CliArgs) -> FsqResult<()> {
    let settings = Settings {
        format: args.format,
        expanded: ExpandedMode::Off,
        timing: Switch::Off,
        wait: if args.no_wait {
            Switch::Off
        } else {
            Switch::On
        },
    };
    match args.command.unwrap_or(CliCommand::Sql(SqlArgs::default())) {
        CliCommand::Sql(sql) => {
            let script = match (sql.execute, sql.file) {
                (Some(statements), _) => Some(statements),
                (None, Some(path)) => Some(
                    std::fs::read_to_string(&path)
                        .map_err(|source| FsqError::file_access(&path, FileAccess::Read, source))?,
                ),
                (None, None) => None,
            };
            let connection = connect(args.project, args.database, args.format).await?;
            match script {
                Some(script) => {
                    Session::new(connection, settings, Interaction::Script)
                        .run_script(&script)
                        .await
                }
                None if std::io::stdin().is_terminal() => {
                    repl::run(Session::new(connection, settings, Interaction::Repl)).await
                }
                None => {
                    let mut piped = String::new();
                    std::io::stdin().read_to_string(&mut piped)?;
                    repl::run_piped(
                        Session::new(connection, settings, Interaction::Script),
                        &piped,
                    )
                    .await
                }
            }
        }
        CliCommand::Export(export_args) => {
            let connection = connect(args.project, args.database, args.format).await?;
            export::run(&connection, &export_args).await
        }
        CliCommand::Import(import_args) => {
            let connection = connect(args.project, args.database, args.format).await?;
            import::run(&connection, &import_args).await
        }
        CliCommand::Describe(target) => {
            let connection = connect(args.project, args.database, args.format).await?;
            Session::new(connection, settings, Interaction::Script)
                .describe(&target)
                .await
        }
        CliCommand::Browse(target) => {
            let mut history = browse::FilterHistory::default();
            match reach(args.project, args.database, args.format).await? {
                Reached::Connected(connection) => {
                    browse::run(&connection, target, &mut history).await
                }
                Reached::Missing(missing) => {
                    browse::run_missing(missing, target, &mut history).await
                }
            }
        }
        CliCommand::Codegen(codegen_args) => {
            let options = &codegen_args.options;
            let snippet = match options.sample_rows() {
                Some(rows) => {
                    let connection = connect(args.project, args.database, args.format).await?;
                    options
                        .sampled(&connection.db, &codegen_args.sql, rows)
                        .await?
                }
                None => options.offline(&codegen_args.sql)?,
            };
            let output = Output::detect();
            output.print(&snippet)
        }
        CliCommand::Index(command) => {
            let connection = connect(args.project, args.database, args.format).await?;
            Session::new(connection, settings, Interaction::Script)
                .run_index(command)
                .await
        }
    }
}

/// Connects to the database, with a spinner while Firestore answers.
async fn connect(
    project: Option<ProjectId>,
    database: DatabaseId,
    format: OutputFormat,
) -> FsqResult<Connection> {
    reach(project, database, format).await?.into_connection()
}

/// Connects as [`connect`] does, and leaves a database that does not exist for the caller.
async fn reach(
    project: Option<ProjectId>,
    database: DatabaseId,
    format: OutputFormat,
) -> FsqResult<Reached> {
    let _spinner = Output::detect().spinner("connecting", format);
    Connection::reach(project, database).await
}
