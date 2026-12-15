//! AstraTerm — a fast, native terminal emulator for Linux.
//!
//! The binary is a thin shell around [`Application`]: it parses the CLI, sets up
//! logging and hands control to the winit event loop.

mod app;
mod askpass;
mod chrome;
mod cli;
mod copy_mode;
mod copy_on_select;
mod hints;
mod idle;
mod ime;
mod ipc;
mod keys;
mod palette;
mod paste;
mod prefs;
mod prompt;
mod shortcuts;
mod ui;
mod word;
mod workspaces;

use anyhow::Context;
use astraterm_platform::paths::StatePaths;
use clap::Parser;
use winit::event_loop::EventLoop;

use app::{Application, UserEvent};
use cli::{Cli, CliCommand};

/// Exit code of a usage error, so a caller can tell it from a cancelled prompt.
const USAGE: i32 = 2;

fn main() -> anyhow::Result<()> {
    // The askpass protocols exec the helper with the prompt as `argv[1]`, so it is
    // `argv[0]` — the `astraterm-askpass` entry point the installer creates next to the
    // binary — that identifies this process as a helper, and it is decided before the
    // CLI is parsed: `astraterm "Password:"` is not a valid argument vector for the
    // terminal (S1). `--askpass` stays as the same mode behind an explicit flag, for
    // tests and manual use.
    match askpass::entry_point(std::env::args_os()) {
        askpass::Entry::Terminal => {}
        askpass::Entry::Prompt(prompt) => return askpass::run(&prompt),
        askpass::Entry::NoPrompt => {
            // The prompt is the whole request: an empty window would ask for nothing.
            eprintln!("{}", askpass::MISSING_PROMPT);
            std::process::exit(USAGE);
        }
    }

    let cli = Cli::parse();

    // The askpass helper is a mode of this same binary but a process of its own: it
    // reads no configuration, creates no session and never reaches the application or
    // its event loop below (S1). Every other invocation starts AstraTerm exactly as
    // before.
    if let Some(prompt) = cli.askpass.as_deref() {
        return askpass::run(prompt);
    }

    if let Some(CliCommand::Msg { socket, action }) = cli.subcommand {
        let socket_path = socket.unwrap_or_else(|| StatePaths::resolve().ipc_socket_path());
        let request = action.into_request();
        match ipc::send_request(&socket_path, &request) {
            Ok(response) if response.ok => {
                if !response.message.is_empty() {
                    println!("{}", response.message);
                }
                return Ok(());
            }
            Ok(response) => {
                eprintln!("{}", response.message);
                std::process::exit(1);
            }
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
    }

    init_tracing(cli.debug);

    // A real event loop with a proxy: PTY threads use it to wake the application
    // instead of the UI polling for output.
    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .context("could not create the winit event loop")?;
    let proxy = event_loop.create_proxy();

    let mut application = Application::new(cli, proxy).context("could not start AstraTerm")?;
    event_loop
        .run_app(&mut application)
        .context("the event loop failed")?;

    tracing::info!("AstraTerm exited cleanly");
    Ok(())
}

/// Initialises structured logging.
///
/// `RUST_LOG` wins when set; `--debug` enables debug logging for this crate. No
/// terminal content, clipboard data or environment secrets are ever logged.
fn init_tracing(debug: bool) {
    let default = if debug {
        "astraterm=debug,astraterm_core=debug"
    } else {
        "astraterm=info,warn"
    };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .try_init();
}
