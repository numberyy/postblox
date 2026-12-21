//! The mail program for the person: a client of the daemon.
//!
//! [`app`] has the state, with the list of mail in [`mail_list`]. [`view`]
//! draws it, and [`commands`] has the keys. This
//! module moves keys, requests, answers and events between them and never
//! waits for one of them alone.

mod app;
mod commands;
mod composer;
mod mail_list;
mod paths;
mod pictures;
mod rows;
mod rules;
mod status;
#[cfg(test)]
mod tests;
mod text;
pub mod theme;
mod view;

use std::ffi::OsStr;
use std::io::{stdout, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use crossterm::cursor::Show;
use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste, Event as Input, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use image::RgbImage;
use ratatui::backend::CrosstermBackend;
use ratatui::DefaultTerminal;
use serde_json::Value;
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::MissedTickBehavior;

use self::app::{App, Call, Errand, Then};
use self::composer::AfterSave;
use self::pictures::Pictures;
use crate::config::TuiConfig;
use crate::ipc::{Client, Event, Topic};
use crate::launch::{self, LaunchError};
use crate::ops::Role;
use crate::picture::{self, PictureError};

/// Time between two looks at the clock.
const TICK: Duration = Duration::from_millis(250);

/// Time between two attempts to find the daemon.
const RETRY_TIME: Duration = Duration::from_secs(2);

/// Longest wait for the last save when the program must end.
const LAST_SAVE_TIME: Duration = Duration::from_secs(5);

/// Most events and answers that one pass of the loop takes before it draws.
const MAX_READY: usize = 256;

type Connection = (Client, mpsc::Receiver<Event>);

/// Why the mail program ended.
#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    /// There is no daemon.
    #[error(transparent)]
    Launch(#[from] LaunchError),
    /// The terminal failed.
    #[error("terminal: {0}")]
    Terminal(#[from] std::io::Error),
    /// The program had to end, and the open message is not stored.
    #[error("the message that you were writing could not be saved")]
    Unsaved,
}

/// Show the mail program until the person quits.
///
/// # Errors
///
/// Returns [`TuiError`] when the daemon does not start or the terminal
/// fails.
pub async fn run(config: TuiConfig) -> Result<(), TuiError> {
    let mut program = Program::new(config.theme, Some(connect().await?));
    let old_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        // The report of the panic is more important than this error.
        let _ = restore();
        old_hook(panic);
    }));
    prepare()?;
    program.pictures = Pictures::ask_terminal();
    let result = program.show().await;
    let saved = program.save_open_message().await;
    let cleared = match program.reported {
        Some(_) => stdout().write_all(status::CLEAR.as_bytes()),
        None => Ok(()),
    };
    let restored = restore();
    result.and(saved)?;
    Ok(cleared.and(restored)?)
}

/// The whole terminal, with nothing drawn yet.
fn screen() -> std::io::Result<DefaultTerminal> {
    DefaultTerminal::new(CrosstermBackend::new(stdout()))
}

/// Take the terminal for the mail program.
fn prepare() -> std::io::Result<()> {
    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen, EnableBracketedPaste)
}

/// Give the terminal back.
fn restore() -> std::io::Result<()> {
    let screen = execute!(stdout(), DisableBracketedPaste, LeaveAlternateScreen, Show);
    disable_raw_mode().and(screen)
}

async fn connect() -> Result<Connection, LaunchError> {
    let (client, events) = launch::connect_or_start(Role::Owner, "tui").await?;
    let topics = [
        Topic::MailNew,
        Topic::MailUpdated,
        Topic::AccountSynced,
        Topic::SyncState,
        Topic::DraftUpdated,
        Topic::ApprovalRequested,
        Topic::ApprovalDecided,
        Topic::SendHeld,
    ];
    client.subscribe(&topics).await?;
    Ok((client, events))
}

struct Program {
    app: App,
    connection: Option<Connection>,
    answers: JoinSet<(Then, Result<Value, String>)>,
    pictures: Pictures,
    /// The file that is read for [`Errand::ReadPicture`]. A picture can need
    /// a lot of memory, so there is one at a time.
    reading: JoinSet<(PathBuf, Result<Option<RgbImage>, PictureError>)>,
    /// The file to read after that one.
    wanted: Option<PathBuf>,
    /// What the terminal knows about requests that wait.
    reported: Option<String>,
}

impl Program {
    fn new(theme: theme::ThemeName, connection: Option<Connection>) -> Self {
        Self {
            app: App::new(theme, Instant::now()),
            connection,
            answers: JoinSet::new(),
            pictures: Pictures::half_blocks(),
            reading: JoinSet::new(),
            wanted: None,
            reported: None,
        }
    }

    async fn show(&mut self) -> Result<(), TuiError> {
        let mut terminal = screen()?;
        let mut keys = Keys::start()?;
        let mut hang_up = signal(SignalKind::hangup())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut connecting: JoinSet<Result<Connection, LaunchError>> = JoinSet::new();
        if let Some((client, _)) = &self.connection {
            if let Some(version) = client.other_version() {
                self.app.complain(format!(
                    "The daemon has version {version}. Quit, then run: postblox stop"
                ));
            }
        }
        self.app.connected();
        let mut must_draw = true;
        loop {
            self.send();
            for errand in std::mem::take(&mut self.app.errands) {
                match errand {
                    Errand::Bell => stdout().write_all(b"\x07")?,
                    Errand::Open(what) => self.open_outside(&what),
                    Errand::ReadPicture(path) => self.wanted = Some(path),
                    Errand::Editor => {
                        // A key asks for the editor: the read that brought it
                        // has ended, and the next one starts after the editor.
                        debug_assert!(!keys.is_reading);
                        self.edit_text().await?;
                        // Not `clear`: it asks the terminal where the cursor
                        // is and waits for the answer.
                        terminal = screen()?;
                        // Ctrl-c in the editor was not for this program.
                        interrupt = signal(SignalKind::interrupt())?;
                    }
                }
            }
            if self.reading.is_empty() {
                if let Some(path) = self.wanted.take() {
                    self.reading.spawn(async move {
                        let picture = picture::load(path.clone()).await;
                        (path, picture)
                    });
                }
            }
            let report = status::waiting(self.app.waiting());
            if report != self.reported {
                let text = report.as_deref().unwrap_or(status::CLEAR);
                stdout().write_all(text.as_bytes())?;
                self.reported = report;
            }
            if must_draw {
                terminal.draw(|frame| view::draw(frame, &mut self.app))?;
            }
            if self.app.has_quit {
                return Ok(());
            }

            must_draw = true;
            let events = self.connection.as_mut().map(|(_, events)| events);
            tokio::select! {
                input = keys.next() => {
                    self.app.now = Instant::now();
                    match input? {
                        Input::Key(key) if key.kind != KeyEventKind::Release => {
                            self.app.on_key(key);
                        }
                        Input::Paste(text) => self.app.on_paste(&text),
                        _ => {}
                    }
                }
                () = ended(&mut hang_up, &mut terminate, &mut interrupt) => return Ok(()),
                event = next_event(events) => {
                    self.app.now = Instant::now();
                    match event {
                        Some(event) => {
                            self.app.on_event(&event);
                            self.take_ready();
                        }
                        None => {
                            self.connection = None;
                            self.app.is_connected = false;
                            connecting.spawn(connect());
                        }
                    }
                }
                Some(Ok((then, answer))) = self.answers.join_next() => {
                    self.app.now = Instant::now();
                    self.app.on_answer(then, answer);
                    self.take_ready();
                }
                Some(Ok((path, picture))) = self.reading.join_next() => {
                    let background = self.app.theme.theme().text.bg;
                    let picture = picture
                        .map(|found| found.map(|p| self.pictures.prepare(p, background)))
                        .map_err(|error| error.to_string());
                    self.app.show_picture(&path, picture);
                }
                Some(Ok(result)) = connecting.join_next() => match result {
                    Ok(found) => {
                        self.connection = Some(found);
                        self.app.connected();
                    }
                    Err(error) => {
                        self.app.complain(error.to_string());
                        connecting.spawn(async {
                            tokio::time::sleep(RETRY_TIME).await;
                            connect().await
                        });
                    }
                },
                _ = tick.tick() => {
                    self.app.now = Instant::now();
                    must_draw = self.app.on_tick();
                }
            }
        }
    }

    /// After an event or an answer, take the others that wait. Not after a
    /// key: the errands of a key, such as the editor, run first.
    fn take_ready(&mut self) {
        let events = self.connection.as_mut().map(|(_, events)| events);
        take_ready(&mut self.app, events, &mut self.answers);
    }

    /// Send the requests of the app. Without a daemon, they fail.
    fn send(&mut self) {
        for Call { op, then } in std::mem::take(&mut self.app.calls) {
            match &self.connection {
                Some((client, _)) => {
                    let client = client.clone();
                    self.answers.spawn(async move {
                        let answer = client.call::<Value>(&op).await;
                        (then, answer.map_err(|error| error.to_string()))
                    });
                }
                None => self
                    .app
                    .on_answer(then, Err("the daemon does not run".into())),
            }
        }
    }

    /// The terminal can go away while the person writes. Their message goes
    /// to Drafts then.
    async fn save_open_message(&mut self) -> Result<(), TuiError> {
        self.app.save(AfterSave::Close);
        let is_saving = |app: &App| app.composer.as_ref().is_some_and(|c| c.is_saving());
        let save = async {
            while is_saving(&self.app) {
                self.send();
                if let Some(Ok((then, answer))) = self.answers.join_next().await {
                    self.app.on_answer(then, answer);
                }
            }
        };
        // Without an answer, the message is still open, and that is checked.
        let _ = tokio::time::timeout(LAST_SAVE_TIME, save).await;
        match self.app.composer {
            Some(_) => Err(TuiError::Unsaved),
            None => Ok(()),
        }
    }

    /// Open a file or an address with the program of the system.
    fn open_outside(&mut self, what: &OsStr) {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let started = tokio::process::Command::new(opener)
            .arg(what)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        match started {
            Ok(mut program) => {
                self.app.say("Opening it in another program");
                self.answers.spawn(async move {
                    let result = match program.wait().await {
                        Ok(status) if status.success() => Ok(Value::Null),
                        Ok(status) => Err(format!("{opener} could not open it: {status}")),
                        Err(error) => Err(format!("{opener}: {error}")),
                    };
                    (Then::Nothing, result)
                });
            }
            Err(error) => self.app.complain(format!("{opener}: {error}")),
        }
    }

    /// Let the person write the text in `$VISUAL` or `$EDITOR`.
    async fn edit_text(&mut self) -> std::io::Result<()> {
        let Some(composer) = &self.app.composer else {
            return Ok(());
        };
        let file = match text_file(composer.text.text()).await {
            Ok(file) => file,
            Err(error) => {
                self.app
                    .complain(format!("no file for the editor: {error}"));
                return Ok(());
            }
        };
        restore()?;
        let edited = run_editor(file.path()).await;
        prepare()?;
        self.app.now = Instant::now();
        // Events can be lost while nobody reads them, and pictures when the
        // screen changes.
        self.app.reload_all();
        self.app.read_picture();
        match (edited, &mut self.app.composer) {
            (Ok(text), Some(composer)) => composer.text = text::Editor::lines(text),
            (Ok(_), None) => {}
            (Err(error), _) => {
                let (_, path) = file.keep()?;
                let path = path.display();
                let text = format!("editor: {error}. Your text is in {path}");
                self.app.complain(text);
            }
        }
        Ok(())
    }
}

/// Wait until something outside wants the program to end.
async fn ended(hang_up: &mut Signal, terminate: &mut Signal, interrupt: &mut Signal) {
    tokio::select! {
        _ = hang_up.recv() => {}
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
}

/// Reads the terminal on a thread of its own, one input for each ask. Thus
/// no read runs while the editor has the terminal: two programs that read
/// the keys share them. A read waits without end, so it is not a task of the
/// runtime, which waits for its tasks when it ends.
struct Keys {
    asks: std::sync::mpsc::SyncSender<()>,
    inputs: mpsc::Receiver<std::io::Result<Input>>,
    /// An ask went out and its input has not come.
    is_reading: bool,
}

impl Keys {
    fn start() -> std::io::Result<Self> {
        let (asks, asked) = std::sync::mpsc::sync_channel(1);
        let (sender, inputs) = mpsc::channel(1);
        std::thread::Builder::new()
            .name("keys".to_owned())
            .spawn(move || {
                while asked.recv().is_ok() {
                    if sender.blocking_send(crossterm::event::read()).is_err() {
                        return;
                    }
                }
            })?;
        Ok(Self {
            asks,
            inputs,
            is_reading: false,
        })
    }

    /// The next input. When the wait stops early, the read goes on, and the
    /// next call gets its input.
    async fn next(&mut self) -> std::io::Result<Input> {
        let ended = || std::io::Error::other("the reader of the terminal ended");
        if !self.is_reading {
            self.asks.send(()).map_err(|_| ended())?;
            self.is_reading = true;
        }
        let input = self.inputs.recv().await.ok_or_else(ended)?;
        self.is_reading = false;
        input
    }
}

/// Take the events and answers that are already here, so that many of them
/// give one drawing. Returns how many it took.
fn take_ready(
    app: &mut App,
    mut events: Option<&mut mpsc::Receiver<Event>>,
    answers: &mut JoinSet<(Then, Result<Value, String>)>,
) -> usize {
    for taken in 0..MAX_READY {
        let event = events
            .as_deref_mut()
            .and_then(|events| events.try_recv().ok());
        if let Some(event) = event {
            app.on_event(&event);
        } else if let Some(Ok((then, answer))) = answers.try_join_next() {
            app.on_answer(then, answer);
        } else {
            return taken;
        }
    }
    MAX_READY
}

/// The next event, or never when there is no connection.
async fn next_event(events: Option<&mut mpsc::Receiver<Event>>) -> Option<Event> {
    match events {
        Some(events) => events.recv().await,
        None => std::future::pending().await,
    }
}

async fn text_file(text: &str) -> std::io::Result<tempfile::NamedTempFile> {
    let file = tempfile::Builder::new()
        .prefix("postblox-")
        .suffix(".txt")
        .tempfile()?;
    tokio::fs::write(file.path(), text).await?;
    Ok(file)
}

/// Returns the text that the person wrote.
async fn run_editor(path: &Path) -> std::io::Result<String> {
    let editor = ["VISUAL", "EDITOR"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "vi".into());
    // The variable can have options, such as `code --wait`.
    let status = tokio::process::Command::new("sh")
        .args(["-c", &format!("{editor} \"$1\""), "sh"])
        .arg(path)
        .status()
        .await?;
    if !status.success() {
        let text = format!("{editor} ended with {status}");
        return Err(std::io::Error::other(text));
    }
    let text = tokio::fs::read_to_string(path).await?;
    Ok(crate::mail::text::clean(&text))
}
