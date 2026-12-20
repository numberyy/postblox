//! `postblox daemon` and `postblox stop`.

use std::fs::{File, Permissions, TryLockError};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use postblox::config::{self, SecretsConfig};
use postblox::daemon::{Daemon, Services};
use postblox::imap::LiveConnector;
use postblox::ipc::{self, Hub};
use postblox::oauth::google::GoogleOAuthHttpClient;
use postblox::one_click::OneClickClient;
use postblox::secrets::{file::FileSecretStore, keyring::KeyringSecretStore, SecretStore};
use postblox::smtp::LiveSubmitter;
use postblox::{db, paths};
use rustix::fs::Mode;
use rustix::process::{kill_process, setsid, umask, Pid, Signal};
use tokio::signal::unix::{signal, SignalKind};

/// Longest wait for a daemon to stop. It first ends a message that it sends.
const STOP_TIMEOUT: Duration = Duration::from_secs(20);

/// Run the daemon until a signal stops it.
pub fn run(background: bool) -> anyhow::Result<()> {
    if background {
        setsid().context("leave the terminal")?;
    }
    umask(Mode::RWXG | Mode::RWXO);
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(!background)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(serve(background));
    // A question of the system keyring can stay open for ever.
    runtime.shutdown_background();
    result
}

async fn serve(background: bool) -> anyhow::Result<()> {
    let (database, socket) = (paths::database()?, paths::socket()?);
    let config = config::load(&paths::config()?)?;
    paths::create_parent(&database).with_context(|| format!("create {}", database.display()))?;
    let _lock = match lock(&paths::lock(&database))? {
        Some(lock) => lock,
        None if background => return Ok(()),
        None => bail!("another daemon uses this database"),
    };

    // Only this user may read the mail. The file can be from version 0.1.
    open_or_create(&database)?.set_permissions(Permissions::from_mode(0o600))?;
    let pool = db::connect(&database)
        .await
        .with_context(|| format!("open {}", database.display()))?;
    let hub = Hub::new();
    let daemon = Daemon::start(Services {
        read_pool: db::connect_readonly(&database).await?,
        pool,
        hub: hub.clone(),
        secrets: secret_store(config.secrets, &database),
        oauth: Arc::new(GoogleOAuthHttpClient::new()?),
        imap: Arc::new(LiveConnector),
        smtp: Arc::new(LiveSubmitter),
        sync: Default::default(),
        one_click: Arc::new(OneClickClient::new()?),
        undo_time: Duration::from_secs(config.sending.undo_seconds.into()),
        agents: config.agents,
    })
    .await?;
    let (mut terminate, mut interrupt) = (
        signal(SignalKind::terminate())?,
        signal(SignalKind::interrupt())?,
    );
    let server = ipc::listen(&socket, daemon.clone(), hub)
        .await
        .with_context(|| format!("listen on {}", socket.display()))?;
    tracing::info!(database = %database.display(), socket = %socket.display(), "ready");

    tokio::select! {
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
    tracing::info!("stopping");
    server.shutdown().await;
    daemon.stop().await;
    Ok(())
}

fn secret_store(config: SecretsConfig, database: &Path) -> Arc<dyn SecretStore> {
    match config {
        SecretsConfig::Keyring {} => Arc::new(KeyringSecretStore::default()),
        SecretsConfig::File { passphrase, path } => {
            let path = path.unwrap_or_else(|| paths::secrets(database));
            Arc::new(FileSecretStore::new(path, passphrase.0.as_str()))
        }
    }
}

/// Make sure that only one daemon uses the database. `None` if another one has
/// the lock. The system releases it when the process ends, for any reason.
fn lock(path: &Path) -> anyhow::Result<Option<File>> {
    let mut file = open_or_create(path)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(error)) => return Err(error.into()),
    }
    file.set_len(0)?;
    write!(file, "{}", std::process::id())?;
    Ok(Some(file))
}

fn open_or_create(path: &Path) -> anyhow::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("open {}", path.display()))
}

/// Stop the daemon and wait until it is gone. This does not use the socket,
/// so that it also stops a daemon of another version.
pub fn stop() -> anyhow::Result<()> {
    let path = paths::lock(&paths::database()?);
    let Some(process) = running(&path)? else {
        println!("the daemon does not run");
        return Ok(());
    };
    let id = process
        .parse()
        .ok()
        .and_then(Pid::from_raw)
        .with_context(|| format!("{} does not name a process", path.display()))?;
    kill_process(id, Signal::TERM)?;
    let deadline = Instant::now() + STOP_TIMEOUT;
    loop {
        match running(&path)? {
            None => println!("stopped"),
            Some(now) if now != process => println!("stopped; an open client started a new one"),
            Some(_) if Instant::now() > deadline => {
                bail!("the daemon (process {process}) does not stop")
            }
            Some(_) => {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
        }
        return Ok(());
    }
}

/// The process id in the lock file, if a daemon has the lock.
fn running(lock: &Path) -> anyhow::Result<Option<String>> {
    if !lock.exists() {
        return Ok(None);
    }
    let mut file = open_or_create(lock)?;
    match file.try_lock() {
        Ok(()) => Ok(None),
        Err(TryLockError::WouldBlock) => {
            let mut process = String::new();
            file.read_to_string(&mut process)?;
            Ok(Some(process))
        }
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}
