//! Commands and answers on one connection.
//!
//! `imap-proto` knows the grammar of an answer. This module knows where an
//! answer ends, and it never takes a refused or a cut answer for an empty
//! one: a command worked only when the server says `OK`.

use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use imap_proto::{MailboxDatum, Outcome, Response, Status};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::ImapError;
use crate::net::{until_stalled, ByteStream, CountedStream, STALL_TIMEOUT};

/// Longest answer to accept. An answer can hold a message.
const MAX_ANSWER: usize = 512 * 1024 * 1024;

pub(super) struct Connection {
    stream: BufReader<CountedStream>,
    bytes: Arc<AtomicU64>,
    /// The answer that arrives. It is kept here, so that a cancelled read
    /// loses nothing.
    answer: Vec<u8>,
    /// Where the last line of `answer` starts.
    line: usize,
    is_complete: bool,
    commands: u32,
    /// The server reported a change of the selected folder that is not the
    /// answer to a command.
    pub(super) is_changed: bool,
}

/// How far a command is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Progress {
    Done,
    /// The server waits for data.
    Ready,
}

impl Connection {
    pub(super) fn new(stream: Box<dyn ByteStream>) -> Self {
        let stream = CountedStream::new(stream);
        Self {
            bytes: stream.counter(),
            stream: BufReader::new(stream),
            answer: Vec::new(),
            line: 0,
            is_complete: false,
            commands: 0,
            is_changed: false,
        }
    }

    /// Read what the server says first.
    pub(super) async fn greet(&mut self, what: &'static str) -> Result<(), ImapError> {
        let bytes = self.bytes.clone();
        until_stalled(what, &bytes, STALL_TIMEOUT, self.step("", &mut |_| false)).await??;
        Ok(())
    }

    /// Run a command. `take` sees each answer and returns whether the answer
    /// belongs to the command.
    pub(super) async fn run(
        &mut self,
        what: &'static str,
        command: &str,
        mut take: impl FnMut(&Response<'_>) -> bool,
    ) -> Result<(), ImapError> {
        match self.begin(what, command, &mut take).await? {
            (_, Progress::Done) => Ok(()),
            (_, Progress::Ready) => Err(unexpected("the server waits for data")),
        }
    }

    /// Send a command that has data, and wait until the server is ready for
    /// it. Returns the name of the command for [`Connection::finish`].
    pub(super) async fn start(
        &mut self,
        what: &'static str,
        command: &str,
    ) -> Result<String, ImapError> {
        match self.begin(what, command, &mut |_| false).await? {
            (tag, Progress::Ready) => Ok(tag),
            (_, Progress::Done) => Err(unexpected("the server did not wait for the data")),
        }
    }

    /// Send the data of a command that was started. A server that then asks
    /// for more only wants to tell why a sign-in failed (RFC 7628), and an
    /// empty line lets it go on.
    pub(super) async fn finish(
        &mut self,
        what: &'static str,
        tag: &str,
        data: &[u8],
    ) -> Result<(), ImapError> {
        let bytes = self.bytes.clone();
        until_stalled(what, &bytes, STALL_TIMEOUT, async {
            self.send(&[data, b"\r\n"]).await?;
            while self.progress(tag, &mut |_| false).await? == Progress::Ready {
                self.send(&[b"\r\n"]).await?;
            }
            Ok(())
        })
        .await?
    }

    /// Wait until the server reports a change. It can be cancelled.
    pub(super) async fn change(&mut self, tag: &str) -> Result<(), ImapError> {
        while !self.is_changed {
            if self.step(tag, &mut |_| false).await? == Some(Progress::Done) {
                return Err(unexpected("the server stopped reporting changes"));
            }
        }
        Ok(())
    }

    /// Give the stream back. Data that arrived already is refused, so nobody
    /// can put answers in front of the encryption.
    pub(super) fn into_stream(self) -> Result<Box<dyn ByteStream>, ImapError> {
        if !self.stream.buffer().is_empty() {
            return Err(unexpected(
                "the server sent data before the encryption started",
            ));
        }
        Ok(self.stream.into_inner().into_inner())
    }

    async fn begin(
        &mut self,
        what: &'static str,
        command: &str,
        take: &mut (impl FnMut(&Response<'_>) -> bool + ?Sized),
    ) -> Result<(String, Progress), ImapError> {
        self.commands += 1;
        let tag = format!("A{}", self.commands);
        let bytes = self.bytes.clone();
        let progress = until_stalled(what, &bytes, STALL_TIMEOUT, async {
            self.send(&[tag.as_bytes(), b" ", command.as_bytes(), b"\r\n"])
                .await?;
            self.progress(&tag, take).await
        })
        .await??;
        Ok((tag, progress))
    }

    async fn send(&mut self, parts: &[&[u8]]) -> Result<(), ImapError> {
        for part in parts {
            self.stream.write_all(part).await?;
        }
        Ok(self.stream.flush().await?)
    }

    async fn progress(
        &mut self,
        tag: &str,
        take: &mut (impl FnMut(&Response<'_>) -> bool + ?Sized),
    ) -> Result<Progress, ImapError> {
        loop {
            if let Some(progress) = self.step(tag, take).await? {
                return Ok(progress);
            }
        }
    }

    /// Read one answer. Returns `None` when more answers follow.
    async fn step(
        &mut self,
        tag: &str,
        take: &mut (impl FnMut(&Response<'_>) -> bool + ?Sized),
    ) -> Result<Option<Progress>, ImapError> {
        let answer = self.read().await?;
        let is_change = !take(&answer) && tells_change(&answer);
        let progress = match &answer {
            Response::Continue(_) => Ok(Some(Progress::Ready)),
            Response::Done {
                tag: done,
                status,
                outcome,
            } if done.0 == tag => match status {
                Status::Ok => Ok(Some(Progress::Done)),
                Status::No => Err(ImapError::Refused(words(outcome))),
                _ => Err(unexpected(&words(outcome))),
            },
            Response::Data {
                status: Status::Bye,
                outcome,
            } => Err(unexpected(&format!(
                "the server ended the connection: {}",
                words(outcome)
            ))),
            _ => Ok(None),
        };
        self.is_changed |= is_change;
        progress
    }

    /// Read until an answer is complete. An answer is one line, and each
    /// block of bytes (literal) that a line announces at its end continues it.
    async fn read(&mut self) -> Result<Response<'_>, ImapError> {
        if std::mem::take(&mut self.is_complete) {
            self.answer.clear();
            // A large message must not hold its memory until the next one.
            self.answer.shrink_to(64 * 1024);
            self.line = 0;
        }
        while !self.is_complete {
            let arrived = self.stream.fill_buf().await?;
            if arrived.is_empty() {
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
            }
            let missing = self.line.saturating_sub(self.answer.len());
            let line_end = arrived.iter().position(|byte| *byte == b'\n');
            let used = match (missing, line_end) {
                (0, Some(end)) => end + 1,
                (0, None) => arrived.len(),
                (missing, _) => missing.min(arrived.len()),
            };
            self.answer.extend_from_slice(&arrived[..used]);
            self.stream.consume(used);
            if missing == 0 && line_end.is_some() {
                match announced(&self.answer, self.line) {
                    Some(length) => self.line = self.answer.len().saturating_add(length),
                    None => self.is_complete = true,
                }
            }
            if self.line.max(self.answer.len()) > MAX_ANSWER {
                return Err(unexpected("the answer of the server is too long"));
            }
        }
        match Response::parse(&self.answer) {
            Ok((_, answer)) => Ok(answer),
            // An answer can contain mail, so the log gets only its start.
            Err(_) => Err(unexpected(&format!(
                "the server sent an answer that is not valid: {}",
                String::from_utf8_lossy(&self.answer[..self.answer.len().min(20)]).trim()
            ))),
        }
    }
}

/// Length of the literal that the last line of `answer` announces. Text for
/// people can end in the same way, but only data has literals.
fn announced(answer: &[u8], line: usize) -> Option<usize> {
    let data = answer.strip_prefix(b"* ")?;
    let word = data.split(|byte| !byte.is_ascii_alphabetic()).next()?;
    let is_text = [&b"OK"[..], b"NO", b"BAD", b"BYE", b"PREAUTH"]
        .iter()
        .any(|status| word.eq_ignore_ascii_case(status));
    if is_text {
        return None;
    }
    let text = answer[line..].strip_suffix(b"}\r\n")?;
    let start = text.iter().rposition(|byte| *byte == b'{')?;
    std::str::from_utf8(&text[start + 1..]).ok()?.parse().ok()
}

fn tells_change(answer: &Response<'_>) -> bool {
    matches!(
        answer,
        Response::MailboxData(MailboxDatum::Exists(_))
            | Response::Expunge(_)
            | Response::Vanished { .. }
            | Response::Fetch(..)
    )
}

fn words(outcome: &Outcome<'_>) -> String {
    let text = outcome.information.as_deref();
    text.unwrap_or("the server gives no reason").to_string()
}

fn unexpected(text: &str) -> ImapError {
    ImapError::Protocol(text.to_string())
}

/// A connection whose other end is in the hands of a test.
#[cfg(test)]
pub(super) fn pair() -> (Connection, BufReader<tokio::io::DuplexStream>) {
    let (near, far) = tokio::io::duplex(64 * 1024);
    (Connection::new(Box::new(near)), BufReader::new(far))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Run `LIST`-like commands against answers that are ready.
    async fn run(answers: &str) -> (Result<(), ImapError>, Vec<String>, bool) {
        let (mut connection, mut server) = pair();
        server.write_all(answers.as_bytes()).await.unwrap();
        server.get_mut().shutdown().await.unwrap();
        let mut seen = Vec::new();
        let result = connection
            .run("test", "TEST", |answer| match answer {
                Response::MailboxData(MailboxDatum::List(list)) => {
                    seen.push(list.name.to_string());
                    true
                }
                _ => false,
            })
            .await;
        (result, seen, connection.is_changed)
    }

    #[tokio::test]
    async fn test_run_only_ok_is_success() {
        let list = "* LIST () \"/\" INBOX\r\n";
        let (result, seen, _) = run(&format!("{list}A1 OK done\r\n")).await;
        assert!(result.is_ok());
        assert_eq!(seen, ["INBOX"]);

        let (refused, ..) = run(&format!("{list}A1 NO [X] too many\r\n")).await;
        assert!(matches!(refused, Err(ImapError::Refused(text)) if text == "[X] too many"));
        let (bad, ..) = run("A1 BAD what\r\n").await;
        assert!(matches!(bad, Err(ImapError::Protocol(text)) if text == "what"));
        let (cut, ..) = run(list).await;
        assert!(matches!(cut, Err(ImapError::Net(_))), "{cut:?}");
        let (bye, ..) = run("* BYE restart\r\n").await;
        assert!(matches!(bye, Err(ImapError::Protocol(text)) if text.ends_with("restart")));
        let (other, ..) = run("A9 OK done\r\n").await;
        assert!(other.is_err(), "the answer to another command");
    }

    #[tokio::test]
    async fn test_run_reads_literals_but_not_in_text_for_people() {
        let (result, seen, _) = run("* OK wait {4}\r\n* LIST () \"/\" {6}\r\na\r\n\"}b\r\n\
             * LIST () \"/\" {0}\r\n\r\nA1 OK {9}\r\n")
        .await;
        result.unwrap();
        assert_eq!(seen, ["a\r\n\"}b", ""]);
    }

    #[tokio::test]
    async fn test_run_notes_a_change_that_is_not_its_answer() {
        for (answer, expected) in [
            ("* 3 EXISTS", true),
            ("* 3 EXPUNGE", true),
            ("* 3 FETCH (FLAGS ())", true),
            ("* 3 RECENT", false),
            ("* OK still here", false),
            ("* LIST () \"/\" a", false),
        ] {
            let (result, _, is_changed) = run(&format!("{answer}\r\nA1 OK done\r\n")).await;
            result.unwrap();
            assert_eq!(is_changed, expected, "{answer}");
        }
    }

    #[tokio::test]
    async fn test_run_answer_that_is_not_valid_does_not_repeat_the_content() {
        for answers in [
            "\r\n",
            "* 1 FETCH (UID 4 NONSENSE secret secret\r\n",
            "\0\n",
        ] {
            let (result, ..) = run(answers).await;
            let Err(ImapError::Protocol(text)) = result else {
                panic!("{result:?}");
            };
            assert!(!text.contains("secret"), "{text}");
        }
        let (long, ..) = run("* 1 FETCH (BODY[] {99999999999}\r\n").await;
        assert!(matches!(long, Err(ImapError::Protocol(_))), "{long:?}");
    }

    #[tokio::test]
    async fn test_finish_sends_the_data_and_gets_the_reason() {
        let (mut connection, mut server) = pair();
        let (result, ()) = tokio::join!(
            async {
                let tag = connection.start("test", "APPEND x {2}").await?;
                connection.finish("test", &tag, b"hi").await
            },
            async {
                let mut line = String::new();
                server.read_line(&mut line).await.unwrap();
                server
                    .write_all(b"* 5 EXISTS\r\n+ ready\r\n")
                    .await
                    .unwrap();
                server.read_line(&mut line).await.unwrap();
                server.write_all(b"+ e30=\r\n").await.unwrap();
                server.read_line(&mut line).await.unwrap();
                assert_eq!(line, "A1 APPEND x {2}\r\nhi\r\n\r\n");
                server
                    .write_all(b"A1 NO [OVERQUOTA] full\r\n")
                    .await
                    .unwrap();
            }
        );
        assert!(matches!(result, Err(ImapError::Refused(text)) if text == "[OVERQUOTA] full"));
        assert!(connection.is_changed);
    }

    #[tokio::test]
    async fn test_change_cancelled_in_the_middle_of_an_answer_loses_nothing() {
        let (mut connection, mut server) = pair();
        server
            .write_all(b"* 4 FETCH (BODY[] {5}\r\nab")
            .await
            .unwrap();
        let short = Duration::from_millis(20);
        let cancelled = tokio::time::timeout(short, connection.change("A1")).await;
        assert!(cancelled.is_err());
        server.write_all(b"cde)\r\nA1 OK done\r\n").await.unwrap();
        connection.change("A1").await.unwrap();
        connection.is_changed = false;
        assert!(connection.change("A1").await.is_err(), "the command ended");
    }

    #[tokio::test]
    async fn test_into_stream_refuses_data_that_came_too_early() {
        for (answers, is_fine) in [("A1 OK go\r\n", true), ("A1 OK go\r\n* OK evil\r\n", false)] {
            let (mut connection, mut server) = pair();
            server.write_all(answers.as_bytes()).await.unwrap();
            connection.run("test", "STARTTLS", |_| false).await.unwrap();
            assert_eq!(connection.into_stream().is_ok(), is_fine);
        }
    }
}
