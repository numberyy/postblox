# Changelog

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and
the versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

The first version that you can use with a real account. Version 0.1 had no
release.

### Added

- `postblox account add`: presets for Gmail, Fastmail, iCloud, Yahoo and Proton
  Mail Bridge, a sign-in check on both servers, and Google sign-in in the
  browser. `account password` and `account remove`.
- `postblox setup claude` and `postblox setup codex`.
- A command line with JSON output and fixed exit codes. It has the same tools as
  the MCP server.
- Rules for agents by action, recipient, agent and account, and a daily limit
  for mail that they send without a question.
- New senders: accept them, or block them and move their mail to spam.
- Changes of mail go to the server: read, star, archive, move, trash, delete.
- One inbox for all accounts, undo, reply to everybody, forward, filters in the
  search, files from mail and from disk.
- Links: `l` opens a link of a message after you see its full address, with a
  warning when the words name another site. `postblox read --links` for agents.
- Pictures: the page of a file shows them in the terminal, and agents get them
  over MCP.
- Files: go to the next one, save all of them, drop files into the composer, and
  remove one of them.
- Unsubscribe: `U` in a conversation leaves the mailing list, with one request, a
  message or its web page. Agents can ask for it with `unsubscribe`.
- A warning for a new sender who looks like somebody that you know: the same name
  with another address, or a site such as `paypa1.com`. Agents get it too.
- Rules that hide mail from agents by person or subject, such as
  `deny read with *@bank.example`. `h` in a conversation writes one.
- A message waits 10 seconds before it goes out. `z` stops it, also when an agent
  sends it.
- The mail program tells the terminal that an agent waits for you (OSC 7501), so
  that the terminal can mark the tab or show a notification.
- `postblox watch` prints each new message as JSON. It first says on standard
  error that it waits.
- `postblox doctor`, `postblox stop`.
- Each release has the program for Linux (x86_64 and ARM) and macOS (Apple
  and Intel), and both crates are on crates.io.
- `just test-mail-server`: tests against Dovecot and a small SMTP server.

### Changed

- One program, `postblox`, replaces `postbloxd`, `postblox-mcp` and
  `postblox-demo-seed`. Commands start the daemon when they need it.
- The socket is now `$XDG_RUNTIME_DIR/postblox/postblox.sock`.
- The daemon checks the rules, and only you can approve. An approval is for the
  exact draft that you saw.
- The mail program is new: one list of conversations, one reader, and a page for
  approvals. A long request must be read to its end before you can approve it.
- A message that you write is saved as a draft when the terminal closes, and the
  text stays when your editor fails.
- Each account has one connection that stays open. A long download does not stop
  other work, and it continues where it ended.
- A conversation is found by `Message-ID`, not by subject.
- A search of an agent from which a rule hides much of the mail takes about half
  the time.
- The list of conversations takes about a third less time. It reads an index,
  not each message with its text.
- A search takes a quarter to a third less time. SQLite maps up to 256 MiB of
  the database file into memory.
- The SQLite in the program is built for speed, not for size. Lists and
  searches take about a sixth less time, and the program is 1 MB larger.
- A search finds the copies of a message in other folders, such as All Mail of
  Gmail, in an index only. It takes about a seventh less time.
- A conversation of HTML mail opens in about a ninth of the time. The daemon
  finds the links of a message only when you press `l`, so the reader shows no
  number of links.
- The reader wraps the text of a message one time, not after each key. In a
  message of 2 MB, a key no longer waits for the wrap of all its text.
- The mail program draws one time for the events and answers that wait
  together, for example during a sync, not one time for each of them.
- A first sync takes about half the time. The conversation of a message is found
  with one query, not with two for each `Message-ID` that the message names.
- A long download opens its folder on the server one time, not again for each
  100 messages. It opens it again only after a change that you asked for.
- Changes that you make one after another, such as an archive of five messages,
  go to the server sooner. The account does not wait for news of the server
  between them, which cost three round trips.
- To mark 500 messages as read takes about 40 % less time. The local copy changes
  in one transaction for each folder, not in one for each message.
- A new message in a folder of 5,000 is synced in about a quarter of the time.
  When the server tells what changed (`CONDSTORE`), the account reads only those
  messages from the database, not all messages of the folder.
- During a download of mail with big files of 4 MiB, your changes wait about a
  tenth as long for the database. The files are written before the
  transaction, not in it.
- Each command to a mail server goes out at once. Before, the second part of a
  command waited for the server to confirm the first part, about 40 ms on
  Linux. The tests with a real mail server take about a ninth less time.
- Rust 1.98 is the oldest version that works. All dependencies are new.

### Fixed

- After the server refused a login, each change that you or an agent asked for
  logged in again at once, and servers lock an account after many failed
  logins. Now the first such change logs in one time, so that a server that is
  ready again, such as a bridge that started, is used at once. Until the time of
  the retry, the other changes get the reason of the refusal.
- The first key after the editor of the mail program did nothing until one more
  key came.
- Reading mail into postblox marked it as read on the server.
- Tools that answer with a list failed in Claude Code.
- A search result could open another message, and the reply went to its sender.
- Control characters in a mail reached the terminal.
- Mail that arrived during a download was late or lost.
- HTML mail lost the space between words and the addresses of links, and hidden
  text reached agents.
- Text below a picture, forwarded messages, invitations and the details of a
  bounce were lost.

### Removed

- The old approval rules ("gates"). Rules of version 0.1 are not kept.
- The profile `release-native`.

[Unreleased]: https://github.com/numberyy/postblox/commits/main
