//! `postblox setup`: registers the MCP server with a coding agent.

use std::ffi::OsString;
use std::process::Command;

use anyhow::{bail, Context};
use clap::ValueEnum;

/// Variables that the MCP server needs to find the same daemon.
const PLACES: [&str; 4] = [
    "POSTBLOX_SOCKET",
    "POSTBLOX_DB",
    "POSTBLOX_CONFIG",
    "POSTBLOX_ATTACHMENTS",
];

/// An agent that has a command to add an MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Client {
    /// Claude Code.
    Claude,
    /// Codex.
    Codex,
}

impl Client {
    fn program(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    /// Claude Code adds a server only to the current project if nobody says
    /// otherwise.
    fn scope(self) -> &'static [&'static str] {
        match self {
            Self::Claude => &["--scope", "user"],
            Self::Codex => &[],
        }
    }

    fn remove(self) -> Vec<OsString> {
        let mut arguments: Vec<OsString> = vec!["mcp".into(), "remove".into()];
        arguments.extend(self.scope().iter().map(OsString::from));
        arguments.push("postblox".into());
        arguments
    }

    fn add(self, places: Vec<(&str, OsString)>, program: OsString) -> Vec<OsString> {
        let mut arguments: Vec<OsString> = vec!["mcp".into(), "add".into()];
        arguments.extend(self.scope().iter().map(OsString::from));
        arguments.push("postblox".into());
        for (name, value) in places {
            let mut place = OsString::from(format!("{name}="));
            place.push(value);
            arguments.extend(["--env".into(), place]);
        }
        arguments.extend(["--".into(), program, "mcp".into()]);
        arguments
    }
}

/// Add the MCP server to `client`, or remove it.
pub fn run(client: Client, remove: bool) -> anyhow::Result<()> {
    let removed = call(client, client.remove())?;
    if remove {
        if !removed.status.success() {
            bail!("{}", said(&removed));
        }
        println!(
            "{} does not have the mail tools any more.",
            client.program()
        );
        return Ok(());
    }
    // It is normal that there was nothing to remove.
    let places = PLACES
        .into_iter()
        .filter_map(|name| Some((name, std::env::var_os(name)?)))
        .collect();
    let program = std::env::current_exe()?.into_os_string();
    let added = call(client, client.add(places, program))?;
    if !added.status.success() {
        bail!("{}", said(&added));
    }
    println!(
        "{} has the mail tools in its next session. Try: \"what is new in my mail?\"\n\
         It can read and write drafts. To send or change mail, it asks you in postblox.",
        client.program()
    );
    Ok(())
}

fn call(client: Client, arguments: Vec<OsString>) -> anyhow::Result<std::process::Output> {
    let program = client.program();
    Command::new(program)
        .args(arguments)
        .output()
        .with_context(|| format!("could not run '{program}'; is it installed?"))
}

fn said(output: &std::process::Output) -> String {
    let text = [&output.stderr[..], &output.stdout[..]].concat();
    String::from_utf8_lossy(&text).trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_add_puts_the_program_after_the_separator() {
        let places = vec![("POSTBLOX_DB", "/a b.db".into())];
        let arguments = Client::Claude.add(places, "/bin/postblox".into());
        assert_eq!(
            arguments,
            [
                "mcp",
                "add",
                "--scope",
                "user",
                "postblox",
                "--env",
                "POSTBLOX_DB=/a b.db",
                "--",
                "/bin/postblox",
                "mcp"
            ]
        );
        assert_eq!(Client::Codex.remove(), ["mcp", "remove", "postblox"]);
    }
}
