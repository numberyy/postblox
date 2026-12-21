//! The real program in an empty directory, as a person and an agent start it.
//! The tests of the program and the tests with a mail server share it.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;

/// Longest wait for something that the program shows or does by itself.
pub const WAIT: Duration = Duration::from_secs(10);

/// Longest run of one command, or wait for one answer of the MCP server. A send
/// waits for its hold of up to 30 seconds, and `stop` waits up to 20 seconds.
pub const ANSWER: Duration = Duration::from_secs(60);

/// Passwords go to a file: the keyring of the system can ask the person.
pub const SECRETS: &str = "[secrets]\nbackend = \"file\"\npassphrase = \"test\"\n";

/// The report of the mail program that an agent waits for the person, and
/// the report that nobody waits any more.
pub const WAITS: &str = "\x1b]7501;state=blocked:kind=permission";
pub const WAITS_NOT: &str = "\x1b]7501;state=clear";

/// Programs that postblox starts, and the file in `calls` that their stand-ins
/// write. No test opens a browser or changes the settings of a coding agent.
/// macOS opens links with `open`, the other systems with `xdg-open`.
const STAND_INS: [(&str, &str); 4] = [
    ("xdg-open", "open"),
    ("open", "open"),
    ("claude", "claude"),
    ("codex", "codex"),
];

/// The files of postblox in a temporary directory.
pub struct Home(TempDir);

impl Home {
    pub fn new() -> Self {
        let home = Self(tempfile::tempdir().unwrap());
        home.configure(SECRETS);
        for directory in ["bin", "calls"] {
            std::fs::create_dir(home.path().join(directory)).unwrap();
        }
        for (program, record) in STAND_INS {
            let calls = home.path().join("calls").join(record);
            home.stand_in(
                program,
                &format!("printf '%s\\n' \"$*\" >> '{}'", calls.display()),
            );
        }
        home
    }

    pub fn path(&self) -> &Path {
        self.0.path()
    }

    pub fn socket(&self) -> PathBuf {
        self.path().join("run/postblox.sock")
    }

    pub fn database(&self) -> PathBuf {
        self.path().join("data/postblox.db")
    }

    pub fn configure(&self, text: &str) {
        std::fs::write(self.path().join("postblox.toml"), text).unwrap();
    }

    /// Run the shell `script` in place of `program` on the PATH of every
    /// command.
    pub fn stand_in(&self, program: &str, script: &str) {
        let path = self.path().join("bin").join(program);
        // Another process writes the file: a file that this one has open for
        // writing can be open in a child of another test, and then it cannot run.
        let status = Command::new("sh")
            .args([
                "-c",
                "printf '#!/bin/sh\\n%s\\n' \"$1\" > \"$2\" && chmod +x \"$2\"",
            ])
            .args(["sh", script])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success(), "{}", path.display());
    }

    /// The arguments of each call of a stand-in, one line for each call.
    pub fn calls(&self, record: &str) -> String {
        std::fs::read_to_string(self.path().join("calls").join(record)).unwrap_or_default()
    }

    pub fn command(&self, arguments: &[&str]) -> Command {
        self.command_of(env!("CARGO_BIN_EXE_postblox").as_ref(), arguments)
    }

    pub fn command_of(&self, program: &Path, arguments: &[&str]) -> Command {
        let system = std::env::var_os("PATH").unwrap_or_default();
        let stand_ins = std::iter::once(self.path().join("bin"));
        let path = std::env::join_paths(stand_ins.chain(std::env::split_paths(&system))).unwrap();
        let mut command = Command::new(program);
        command
            .args(arguments)
            .current_dir(self.path())
            .env("POSTBLOX_SOCKET", self.socket())
            .env("POSTBLOX_DB", self.database())
            .env("POSTBLOX_CONFIG", self.path().join("postblox.toml"))
            // `setup` gives it to the agent.
            .env_remove("POSTBLOX_ATTACHMENTS")
            .env("PATH", path)
            .stdin(Stdio::null());
        command
    }

    pub fn run(&self, arguments: &[&str]) -> Output {
        self.run_with_input(arguments, "")
    }

    /// Run a command with `input` on its standard input.
    pub fn run_with_input(&self, arguments: &[&str], input: &str) -> Output {
        self.try_run(arguments, input)
            .unwrap_or_else(|| panic!("postblox {arguments:?} did not end in {ANSWER:?}"))
    }

    /// A command of agents that must succeed, and its answer.
    pub fn agent(&self, arguments: &[&str]) -> Value {
        self.agent_with_input(arguments, "")
    }

    pub fn agent_with_input(&self, arguments: &[&str], input: &str) -> Value {
        let output = self.run_with_input(arguments, input);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{arguments:?}: {error}");
        json_of(&output.stdout)
    }

    /// `None` when the command did not end in time. It is killed then.
    fn try_run(&self, arguments: &[&str], input: &str) -> Option<Output> {
        let mut child = self
            .command(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A short text fits into the pipe, so the write does not wait for the
        // command. The end of the pipe is the end of the input.
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
        drop(stdin);
        // Read both while the command runs: a full pipe stops it.
        let stdout = read_to_end(child.stdout.take().unwrap());
        let stderr = read_to_end(child.stderr.take().unwrap());
        let status = end(&mut child, ANSWER)?;
        Some(Output {
            status,
            stdout: stdout.join().unwrap(),
            stderr: stderr.join().unwrap(),
        })
    }

    #[allow(dead_code, reason = "the tests with a mail server do not use it")]
    pub fn mode(&self, path: &str) -> u32 {
        let metadata = std::fs::metadata(self.path().join(path)).unwrap();
        metadata.permissions().mode() & 0o777
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let log = self.database().with_file_name("postbloxd.log");
            let text = std::fs::read_to_string(log).unwrap_or_default();
            eprintln!("log of the daemon:\n{text}");
        }
        // A panic here, after a failure, would end the whole test process.
        if self.try_run(&["stop"], "").is_none() {
            eprintln!("the daemon did not stop");
        }
    }
}

fn read_to_end(mut from: impl Read + Send + 'static) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        from.read_to_end(&mut bytes).unwrap();
        bytes
    })
}

/// Wait for the end of `child`, and kill it after `time`. `None` if it was
/// killed.
fn end(child: &mut Child, time: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + time;
    while Instant::now() <= deadline {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // Both fail only when it ended at this moment.
    let _ = child.kill();
    let _ = child.wait();
    None
}

/// Wait until `check` gives a value, for things that the program does not
/// announce.
pub fn wait_until<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "{what} did not happen in {WAIT:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn json_of(bytes: &[u8]) -> Value {
    let text = String::from_utf8_lossy(bytes);
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{error}: {text}"))
}

/// The lines of an output of a program. A thread reads them, so that a wait
/// for the next one has an end.
pub struct Lines(Receiver<String>);

impl Lines {
    pub fn new(from: impl Read + Send + 'static) -> Self {
        let (sender, receiver) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(from).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Self(receiver)
    }

    /// Panics after [`ANSWER`], and at the end of the output.
    pub fn next_line(&mut self) -> String {
        match self.0.recv_timeout(ANSWER) {
            Ok(line) => line,
            Err(error) => panic!("no line ({error})"),
        }
    }
}

/// An MCP client.
pub struct Agent {
    pub child: Child,
    /// `None` after the client went away.
    input: Option<ChildStdin>,
    output: Lines,
}

impl Agent {
    pub fn new(home: &Home) -> Self {
        Self::start(home.command(&["mcp"]))
    }

    pub fn start(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut agent = Self {
            input: child.stdin.take(),
            output: Lines::new(child.stdout.take().unwrap()),
            child,
        };
        agent.write(json!({"id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "test-agent", "version": "1"},
        }}));
        assert_eq!(
            agent.read()["result"]["serverInfo"]["name"],
            json!("postblox")
        );
        agent.write(json!({"method": "notifications/initialized"}));
        agent
    }

    pub fn write(&mut self, mut message: Value) {
        message["jsonrpc"] = json!("2.0");
        writeln!(self.input.as_mut().unwrap(), "{message}").unwrap();
    }

    pub fn read(&mut self) -> Value {
        json_of(self.output.next_line().as_bytes())
    }

    pub fn call(&mut self, name: &str, arguments: Value) -> Value {
        let params = json!({"name": name, "arguments": arguments});
        self.write(json!({"id": 1, "method": "tools/call", "params": params}));
        self.read()["result"].take()
    }

    /// Go away, and wait for the end of the server.
    #[allow(dead_code, reason = "the tests with a mail server do not use it")]
    pub fn leave(&mut self) -> ExitStatus {
        self.input = None;
        end(&mut self.child, ANSWER).expect("the MCP server did not end")
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.input = None;
        // After a failure the server can hang, and the next test must not wait.
        let time = match std::thread::panicking() {
            true => Duration::ZERO,
            false => ANSWER,
        };
        end(&mut self.child, time);
    }
}

/// A program in a terminal that the test controls, such as the mail program.
pub struct Terminal {
    pub program: Child,
    keys: File,
    output: Receiver<Vec<u8>>,
    /// Output after the end of the last text that a check found.
    seen: Vec<u8>,
    /// All output that a check read, for a check that something never came.
    transcript: Vec<u8>,
    /// What the output in `transcript` drew.
    screen: Screen,
}

impl Terminal {
    /// Start `command` in a terminal of 80 x 24. As in a real terminal, it is
    /// the controlling terminal: `account add` reads the password from
    /// /dev/tty.
    pub fn open(mut command: Command) -> Self {
        use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};
        use rustix::termios::{tcsetwinsize, Winsize};

        let keys = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&keys).unwrap();
        unlockpt(&keys).unwrap();
        let path = ptsname(&keys, Vec::new()).unwrap();
        let screen = File::options()
            .read(true)
            .write(true)
            .open(path.to_str().unwrap())
            .unwrap();
        let size = Winsize {
            ws_row: ROWS as u16,
            ws_col: COLUMNS as u16,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        tcsetwinsize(&screen, size).unwrap();
        // SAFETY: the closure makes only system calls, which a child may make
        // between fork and exec. Standard input is the terminal at this point.
        unsafe {
            command.pre_exec(|| {
                rustix::process::setsid()?;
                rustix::process::ioctl_tiocsctty(rustix::stdio::stdin())?;
                Ok(())
            });
        }
        let program = command
            .env("TERM", "xterm-256color")
            .stdin(screen.try_clone().unwrap())
            .stdout(screen.try_clone().unwrap())
            .stderr(screen)
            .spawn()
            .unwrap();
        let keys = File::from(keys);
        let mut from_program = keys.try_clone().unwrap();
        let (sender, output) = channel();
        std::thread::spawn(move || {
            let mut bytes = [0; 4096];
            // Linux reports an error when the program has closed the terminal.
            while let Ok(count @ 1..) = from_program.read(&mut bytes) {
                // The program asks what the terminal can do. This one is
                // there, and it can do nothing.
                if bytes[..count].windows(4).any(|part| part == b"\x1b[5n") {
                    from_program.write_all(b"\x1b[0n").unwrap();
                }
                if sender.send(bytes[..count].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            program,
            keys,
            output,
            seen: Vec::new(),
            transcript: Vec::new(),
            screen: Screen::new(),
        }
    }

    /// Wait for a text that the output after the last found text writes or
    /// changes. The next check looks only at the output after it, so check the
    /// texts of one screen from the top.
    pub fn sees(&mut self, text: &str) {
        if !self.try_sees(text, WAIT) {
            panic!("no '{text}' on the screen:\n{}", self.screen);
        }
    }

    /// [`Terminal::sees`] for a check that repeats: `false` when the text did
    /// not come in `time`.
    pub fn try_sees(&mut self, text: &str, time: Duration) -> bool {
        self.wait(Instant::now() + time, |terminal| terminal.find(text))
    }

    /// Wait for texts that come in any order.
    pub fn sees_all(&mut self, texts: &[&str]) {
        let is_seen = self.wait(Instant::now() + WAIT, |terminal| {
            let ends: Option<Vec<usize>> = texts.iter().map(|text| terminal.find(text)).collect();
            Some(ends?.into_iter().max().unwrap_or(0))
        });
        if !is_seen {
            panic!("not all of {texts:?} on the screen:\n{}", self.screen);
        }
    }

    /// Read output until `found` gives the end of what it looks for in
    /// `seen`, and forget the output up to there.
    fn wait(&mut self, deadline: Instant, found: impl Fn(&Self) -> Option<usize>) -> bool {
        loop {
            if let Some(end) = found(self) {
                self.seen.drain(..end);
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(bytes) = self.output.recv_timeout(left) else {
                return false;
            };
            self.seen.extend_from_slice(&bytes);
            self.transcript.extend_from_slice(&bytes);
            self.screen.draw(&bytes, self.transcript.len());
        }
    }

    /// Wait until a row of the screen is `text`, also when the output drew it
    /// before the last found text: a check of what the screen shows, not of
    /// what changed.
    #[allow(dead_code, reason = "the tests with a mail server do not use it")]
    pub fn shows_row(&mut self, text: &str) {
        let is_shown = self.wait(Instant::now() + WAIT, |terminal| {
            terminal.screen.has_row(text).then_some(0)
        });
        if !is_shown {
            panic!("no row '{text}' on the screen:\n{}", self.screen);
        }
    }

    /// The end in `seen` of the first `text`. The program draws only the cells
    /// that changed, so a text on the screen whose cells `seen` drew only in
    /// part also counts. Reports to the terminal are only in the output.
    fn find(&self, text: &str) -> Option<usize> {
        let start = self.transcript.len() - self.seen.len();
        let on_screen = self.screen.find(text, start).map(|end| end - start);
        find(&self.seen, text).into_iter().chain(on_screen).min()
    }

    pub fn press(&mut self, keys: &str) {
        self.keys.write_all(keys.as_bytes()).unwrap();
    }

    /// Press `keys` again until `text` comes, for a key that the program
    /// refuses for a moment, such as y for a question that is new.
    #[allow(dead_code, reason = "the tests of the program do not use it")]
    pub fn press_until(&mut self, keys: &str, text: &str) {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            self.press(keys);
            if self.try_sees(text, Duration::from_millis(500)) {
                return;
            }
        }
        panic!("no '{text}' after {keys:?} on the screen:\n{}", self.screen);
    }

    /// Paste a text, as a terminal does when a file is dropped on it.
    #[allow(dead_code, reason = "the tests of the program do not use it")]
    pub fn paste(&mut self, text: &str) {
        self.press(&format!("\x1b[200~{text}\x1b[201~"));
    }

    pub fn ends(&mut self) -> ExitStatus {
        end(&mut self.program, ANSWER).expect("the program did not end")
    }
}

impl Drop for Terminal {
    /// After a failure the program still runs, and it would start the daemon
    /// again.
    fn drop(&mut self) {
        // Both fail only when the program has ended.
        let _ = self.program.kill();
        let _ = self.program.wait();
    }
}

/// The end of the first `text` in `bytes`.
fn find(bytes: &[u8], text: &str) -> Option<usize> {
    let text = text.as_bytes();
    let start = bytes.windows(text.len()).position(|part| part == text)?;
    Some(start + text.len())
}

const ROWS: usize = 24;
const COLUMNS: usize = 80;

/// The cells of a terminal, from the output of a program. It knows only what
/// the programs of postblox write: text, cursor moves and clearing.
struct Screen {
    /// The character of each cell, and the length of the output after the
    /// part that drew it. The right half of a wide character is `None`.
    rows: Vec<Vec<(Option<char>, usize)>>,
    row: usize,
    column: usize,
    /// The start of a sequence that the next output ends.
    rest: Vec<u8>,
}

impl Screen {
    fn new() -> Self {
        Self {
            rows: vec![Self::blank(0); ROWS],
            row: 0,
            column: 0,
            rest: Vec::new(),
        }
    }

    fn blank(end: usize) -> Vec<(Option<char>, usize)> {
        vec![(Some(' '), end); COLUMNS]
    }

    /// Draw `output`, which ends at `end` in the whole output.
    fn draw(&mut self, output: &[u8], end: usize) {
        let mut bytes = std::mem::take(&mut self.rest);
        bytes.extend_from_slice(output);
        let start = end - bytes.len();
        let mut at = 0;
        while at < bytes.len() {
            match self.step(&bytes[at..], start + at) {
                Some(length) => at += length,
                None => {
                    self.rest = bytes.split_off(at);
                    return;
                }
            }
        }
    }

    /// Apply the first sequence or character of `bytes`, which start at
    /// `start` in the whole output. Returns its length, or `None` if it is
    /// not complete.
    fn step(&mut self, bytes: &[u8], start: usize) -> Option<usize> {
        match bytes[0] {
            0x1b => match bytes.get(1)? {
                b'[' => {
                    let length = 3 + bytes[2..].iter().position(|b| (0x40..=0x7e).contains(b))?;
                    self.control(&bytes[2..length - 1], bytes[length - 1], start + length);
                    Some(length)
                }
                // Reports such as a title or the state of an agent end with
                // BEL or ST.
                b']' | b'P' | b'_' => {
                    let ending = bytes[2..]
                        .windows(2)
                        .position(|pair| pair[0] == 0x07 || pair == b"\x1b\\");
                    match ending {
                        Some(index) if bytes[2 + index] == 0x07 => Some(3 + index),
                        Some(index) => Some(4 + index),
                        None if bytes.last() == Some(&0x07) => Some(bytes.len()),
                        None => None,
                    }
                }
                _ => Some(2),
            },
            b'\r' => {
                self.column = 0;
                Some(1)
            }
            b'\n' => {
                self.next_row(start + 1);
                Some(1)
            }
            0x08 => {
                self.column = self.column.saturating_sub(1);
                Some(1)
            }
            byte if byte < 0x20 || byte == 0x7f => Some(1),
            byte => {
                let length = match byte {
                    0xf0.. => 4,
                    0xe0.. => 3,
                    0xc0.. => 2,
                    _ => 1,
                };
                let part = bytes.get(..length)?;
                let character = std::str::from_utf8(part)
                    .map_or('\u{fffd}', |text| text.chars().next().unwrap_or('\u{fffd}'));
                self.write(character, start + length);
                Some(length)
            }
        }
    }

    fn control(&mut self, parameters: &[u8], command: u8, end: usize) {
        let text = String::from_utf8_lossy(parameters);
        let numbers: Vec<usize> = text.split(';').map(|n| n.parse().unwrap_or(1)).collect();
        match (command, text.as_ref()) {
            (b'H' | b'f', _) => {
                self.row = numbers[0].clamp(1, ROWS) - 1;
                self.column = numbers.get(1).copied().unwrap_or(1).clamp(1, COLUMNS) - 1;
            }
            (b'J', "2" | "3") | (b'h', "?1049") => self.rows = vec![Self::blank(end); ROWS],
            (b'K', "" | "0") => {
                for cell in &mut self.rows[self.row][self.column..] {
                    *cell = (Some(' '), end);
                }
            }
            _ => {}
        }
    }

    fn write(&mut self, character: char, end: usize) {
        use unicode_width::UnicodeWidthChar;

        let width = character.width().unwrap_or(0);
        if width == 0 {
            return;
        }
        if self.column + width > COLUMNS {
            self.column = 0;
            self.next_row(end);
        }
        let row = &mut self.rows[self.row];
        row[self.column] = (Some(character), end);
        if width == 2 {
            row[self.column + 1] = (None, end);
        }
        self.column += width;
    }

    fn next_row(&mut self, end: usize) {
        if self.row + 1 < ROWS {
            self.row += 1;
        } else {
            self.rows.remove(0);
            self.rows.push(Self::blank(end));
        }
    }

    /// The end of the earliest drawing of `text` in a row that output after
    /// `since` drew at least in part.
    fn has_row(&self, text: &str) -> bool {
        self.rows.iter().any(|row| {
            let line: String = row.iter().filter_map(|cell| cell.0).collect();
            line.trim() == text
        })
    }

    fn find(&self, text: &str, since: usize) -> Option<usize> {
        let wanted: Vec<char> = text.chars().collect();
        let mut earliest = None;
        for row in &self.rows {
            let cells: Vec<(char, usize)> = row
                .iter()
                .filter_map(|&(character, end)| Some((character?, end)))
                .collect();
            for part in cells.windows(wanted.len()) {
                let is_text = part.iter().zip(&wanted).all(|(cell, c)| cell.0 == *c);
                let end = part.iter().map(|cell| cell.1).max().unwrap_or(0);
                if is_text && end > since && earliest.is_none_or(|known| end < known) {
                    earliest = Some(end);
                }
            }
        }
        earliest
    }
}

impl std::fmt::Display for Screen {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for row in &self.rows {
            let line: String = row.iter().filter_map(|cell| cell.0).collect();
            writeln!(formatter, "{}", line.trim_end())?;
        }
        Ok(())
    }
}
