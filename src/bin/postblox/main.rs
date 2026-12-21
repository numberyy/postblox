//! `postblox` — the mail program, its daemon, and its tools for agents.

#![warn(missing_docs)]

mod account;
mod daemon;
mod doctor;
mod setup;

use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Context;
use clap::{Parser, Subcommand};
use postblox::ipc::{ClientError, ErrorCode, RpcError, Topic};
use postblox::launch::{self, LaunchError};
use postblox::ops::{Op, Role};
use postblox::tools::Tool;
use postblox::{config, mcp, paths, tui};
use serde_json::{json, Value};

/// Email for you and your coding agents.
///
/// Without a command, postblox opens the mail program. The commands for mail
/// print JSON and follow the rules for agents: sending and changing mail can
/// wait for your approval in the mail program.
#[derive(Parser)]
#[command(version, after_help = EXIT_CODES)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

const EXIT_CODES: &str = "\
Exit codes: 0 done, 1 failed, 2 wrong arguments, 3 not found, 4 not allowed, \
5 the mail server failed. The commands for mail print an error as JSON on \
standard error.";

/// Text of each message that `watch` prints.
const WATCH_CHARS: usize = 20_000;

#[derive(Subcommand)]
enum Command {
    #[command(flatten)]
    Tool(Tool),
    /// Wait for new mail. Prints each message as one line of JSON, after a
    /// line on standard error that says that it waits.
    Watch {
        /// Stop after the first message.
        #[arg(long)]
        once: bool,
    },
    /// Add or remove a mail account, or change its password.
    #[command(subcommand)]
    Account(account::Command),
    /// Give a coding agent the mail tools.
    Setup {
        /// The agent.
        client: setup::Client,
        /// Take the tools away again.
        #[arg(long)]
        remove: bool,
    },
    /// Check the installation and the accounts.
    Doctor,
    /// Run the MCP server on standard input and output.
    Mcp,
    /// Run the daemon. The other commands start it when they need it.
    Daemon {
        /// Keep running after the terminal closes.
        #[arg(long)]
        background: bool,
    },
    /// Stop the daemon.
    Stop,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        None => open_mail_program(),
        Some(Command::Tool(tool)) => return run_tool(tool),
        Some(Command::Watch { once }) => watch(once),
        Some(Command::Account(command)) => account::run(command),
        Some(Command::Setup { client, remove }) => setup::run(client, remove),
        Some(Command::Doctor) => return doctor::run(),
        Some(Command::Mcp) => serve_mcp(),
        Some(Command::Daemon { background }) => daemon::run(background),
        Some(Command::Stop) => daemon::stop(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("postblox: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// A runtime for a client, which mostly waits.
fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

fn open_mail_program() -> anyhow::Result<()> {
    if !std::io::stdout().is_terminal() {
        anyhow::bail!("the mail program needs a terminal; see postblox --help for commands");
    }
    let config = config::load(&paths::config()?)?;
    Ok(runtime()?.block_on(tui::run(config.tui))?)
}

fn serve_mcp() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::WARN)
        .init();
    Ok(runtime()?.block_on(mcp::serve_stdio())?)
}

fn watch(once: bool) -> anyhow::Result<()> {
    runtime()?.block_on(async {
        let (client, mut events) = launch::connect_or_start(Role::Agent, "cli").await?;
        client.subscribe(&[Topic::MailNew]).await?;
        eprintln!("postblox: waiting for new mail");
        while let Some(event) = events.recv().await {
            if event.topic == Topic::Lagged {
                eprintln!("postblox: some messages are not shown here; search for them");
                continue;
            }
            let read = Op::MailRead {
                ids: vec![serde_json::from_value(event.data["message_id"].clone())?],
                thread: false,
                offset: 0,
                limit: WATCH_CHARS,
                links: false,
            };
            print_json(&client.call::<Value>(&read).await?["items"][0])?;
            if once {
                return Ok(());
            }
        }
        anyhow::bail!("the daemon stopped")
    })
}

fn run_tool(tool: Tool) -> ExitCode {
    let answer = match complete(tool).and_then(|tool| tool.into_op().map_err(anyhow::Error::msg)) {
        Err(error) => {
            let error = RpcError::bad_args(format!("{error:#}"));
            eprintln!("{}", LaunchError::from(ClientError::Rpc(error)).describe());
            return ExitCode::from(2);
        }
        Ok(op) => runtime()
            .map_err(|error| LaunchError::Start(error.to_string()))
            .and_then(|runtime| {
                runtime.block_on(async {
                    let (client, _) = launch::connect_or_start(Role::Agent, "cli").await?;
                    Ok(client.call::<Value>(&op).await?)
                })
            }),
    };
    match answer {
        Ok(Value::Null) => print_json(&json!({"status": "done"})),
        Ok(answer) => print_json(&answer),
        Err(error) => {
            eprintln!("{}", error.describe());
            return ExitCode::from(exit_code(error.code()));
        }
    }
    .map_or(ExitCode::FAILURE, |()| ExitCode::SUCCESS)
}

fn exit_code(code: Option<ErrorCode>) -> u8 {
    match code {
        Some(ErrorCode::BadArgs) => 2,
        Some(ErrorCode::NotFound) => 3,
        Some(ErrorCode::Denied) => 4,
        Some(
            ErrorCode::AuthFailed
            | ErrorCode::Offline
            | ErrorCode::Refused
            | ErrorCode::SendUnknown,
        ) => 5,
        Some(ErrorCode::Conflict | ErrorCode::TooLarge | ErrorCode::Internal) | None => 1,
    }
}

/// Read the text from standard input for `-`, and make paths absolute: the
/// daemon has another working directory.
fn complete(mut tool: Tool) -> anyhow::Result<Tool> {
    let (text, files) = match &mut tool {
        Tool::Draft(draft) => (&mut draft.text, &mut draft.attach),
        Tool::DraftUpdate(draft) => (&mut draft.text, &mut draft.attach),
        _ => return Ok(tool),
    };
    if text.as_deref() == Some("-") {
        let mut input = String::new();
        std::io::stdin()
            .read_to_string(&mut input)
            .context("the text on standard input is not readable")?;
        *text = Some(input);
    }
    for file in files.iter_mut().flatten() {
        if file.parse::<uuid::Uuid>().is_err() {
            let path: PathBuf = std::path::absolute(&*file)?;
            *file = path
                .into_os_string()
                .into_string()
                .map_err(|path| anyhow::anyhow!("{} is not valid UTF-8", path.display()))?;
        }
    }
    Ok(tool)
}

/// Print one line for programs, or several for a person.
fn print_json(value: &Value) -> std::io::Result<()> {
    let mut output = std::io::stdout().lock();
    if output.is_terminal() {
        writeln!(output, "{value:#}")
    } else {
        writeln!(output, "{value}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn test_command_line_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn test_complete_makes_paths_absolute_and_keeps_ids() {
        let id = uuid::Uuid::new_v4().to_string();
        let arguments = ["postblox", "draft", "--attach", "a b.txt", "--attach", &id];
        let Some(Command::Tool(tool)) = Cli::parse_from(arguments).command else {
            panic!("expected a tool");
        };
        let Tool::Draft(draft) = complete(tool).unwrap() else {
            panic!("expected a draft");
        };
        let files = draft.attach.unwrap();
        assert!(files[0].starts_with('/') && files[0].ends_with("/a b.txt"));
        assert_eq!(files[1], id);
    }
}
