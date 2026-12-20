//! `postblox doctor`: says what works and what to do about the rest.

use std::process::ExitCode;
use std::time::Duration;

use postblox::launch::{self, LaunchError};
use postblox::models::{Account, SyncStatus};
use postblox::ops::{Op, Role};
use postblox::{config, paths};
use serde_json::Value;

/// Longest wait for the mail servers.
const SYNC_TIME: Duration = Duration::from_secs(20);

struct Report {
    is_good: bool,
}

impl Report {
    fn line(&mut self, is_good: bool, what: &str, detail: &str) {
        self.is_good &= is_good;
        println!(
            "{}  {what}: {detail}",
            if is_good { "ok  " } else { "FAIL" }
        );
    }
}

pub fn run() -> ExitCode {
    let mut report = Report { is_good: true };
    if let Err(error) = check(&mut report) {
        report.line(false, "postblox", &format!("{error:#}"));
    }
    if report.is_good {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn check(report: &mut Report) -> anyhow::Result<()> {
    let path = paths::config()?;
    match config::load(&path) {
        Ok(_) if path.exists() => report.line(true, "settings", &path.display().to_string()),
        Ok(_) => report.line(true, "settings", "no file, all defaults"),
        Err(error) => report.line(false, "settings", &error.to_string()),
    }
    let database = paths::database()?;
    report.line(true, "database", &database.display().to_string());
    report.line(true, "log", &paths::log(&database).display().to_string());
    super::runtime()?.block_on(check_daemon(report))?;
    Ok(())
}

async fn check_daemon(report: &mut Report) -> Result<(), LaunchError> {
    let client = match launch::connect_or_start(Role::Owner, "doctor").await {
        Ok((client, _)) => client,
        Err(error) => {
            report.line(false, "daemon", &error.to_string());
            return Ok(());
        }
    };
    match client.other_version() {
        None => report.line(true, "daemon", &paths::socket()?.display().to_string()),
        Some(version) => report.line(
            false,
            "daemon",
            &format!("it runs version {version}; stop it with: postblox stop"),
        ),
    }
    let accounts: Vec<Account> = client.call(&Op::AccountList {}).await?;
    if accounts.is_empty() {
        report.line(
            false,
            "accounts",
            "none; add one with: postblox account add",
        );
    }
    // The state of an account is only known after a try. A first sync can be
    // long, and the state below also says how a failed one ended.
    let sync = Op::AccountSync { account: None };
    let _ = tokio::time::timeout(SYNC_TIME, client.call::<Value>(&sync)).await;
    let accounts: Vec<Account> = client.call(&Op::AccountList {}).await?;
    for account in accounts {
        let synced = account.last_synced_at.map_or_else(
            || "the first sync did not end yet".into(),
            |time| {
                format!(
                    "synced {}",
                    time.with_timezone(&chrono::Local).format("%F %R")
                )
            },
        );
        match (account.sync_status, account.sync_error) {
            (SyncStatus::Error, error) => {
                let error = error.unwrap_or_else(|| "the sync failed".into());
                report.line(false, &account.email, &format!("{error}; {synced}"));
            }
            _ => report.line(true, &account.email, &synced),
        }
    }
    Ok(())
}
