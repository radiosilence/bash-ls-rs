//! bash-ls-rs, a language server for bash.

mod assists;
mod checks;
mod commands;
mod completion;
mod config;
mod declarations;
mod discovery;
mod document;
mod functions;
mod inputs;
mod mise;
mod navigation;
mod process;
mod rename;
mod server;
mod shebang;
mod shellcheck;
mod shfmt;
mod sourcing;
mod structure;
mod syntax;
mod tasks;
mod tokens;
mod typing;
mod values;
mod words;
mod workspace;

use std::process::ExitCode;

use clap::{Parser, Subcommand};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::prelude::*;

use config::LogLevel;

#[derive(Parser)]
#[command(version, about, arg_required_else_help = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Speak the language server protocol over standard input and output
    Start,
}

fn main() -> ExitCode {
    let Cli {
        command: Command::Start,
    } = Cli::parse();
    // The protocol has standard output, so the log goes to standard error, which editors keep.
    let (filter, level) = tracing_subscriber::reload::Layer::new(LevelFilter::INFO);
    let log = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .without_time();
    tracing_subscriber::registry().with(filter).with(log).init();
    let set_level = move |wanted| {
        let _ = level.reload(match wanted {
            LogLevel::Debug => LevelFilter::DEBUG,
            LogLevel::Info => LevelFilter::INFO,
            LogLevel::Warning => LevelFilter::WARN,
            LogLevel::Error => LevelFilter::ERROR,
        });
    };

    let (connection, threads) = lsp_server::Connection::stdio();
    let served = server::run(connection, Box::new(set_level));
    match served.and_then(|()| Ok(threads.join()?)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("bash-ls-rs: {error:#}");
            ExitCode::FAILURE
        }
    }
}
