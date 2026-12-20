# postblox

[![CI](https://github.com/numberyy/postblox/actions/workflows/ci.yml/badge.svg)](https://github.com/numberyy/postblox/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/License-MIT_OR_Apache--2.0-blue.svg)](LICENSE-MIT)

**Your coding agent works with your mail, and nothing leaves without your
approval.**

postblox connects to the mail accounts that you have. It keeps a local copy,
and gives it to two users: you, in a fast mail program in the terminal, and
your coding agent, as MCP tools and as a command line with JSON output.

- **Agents read and write drafts. You send.** To send, archive, move or delete
  mail, an agent asks. You see the exact message and press `y` or `n`. If the
  draft changes after the question, the approval ends.
- **Rules for what you trust.** For example `allow send to *@mycompany.com by
  codex` or `deny read in private@example.com`. A daily limit holds for mail
  that agents send without a question.
- **A complete mail program.** All accounts in one inbox, search, conversations,
  a composer, links, pictures and files, undo. Changes go to the server. New mail
  in the inbox is here in about a second, and changes in other folders in five
  minutes or less.
- **Local.** One program and one SQLite file. No account with us, no server of
  ours, no tracking.

> **Status:** before version 1.0. It is tested against Dovecot. Gmail, Fastmail,
> iCloud, Yahoo and Proton Mail Bridge have presets, but tell us how they work
> for you.

![The inbox of postblox, with two requests of agents](assets/inbox.png)

![An agent asks to send a reply, and the keys to approve or deny it](assets/approval.png)

## Start

You need Linux or macOS, and Rust 1.98 or newer.

```sh
cargo install --git https://github.com/numberyy/postblox --locked
postblox account add you@example.com   # asks for the password, checks both servers
postblox setup claude                  # or: postblox setup codex
postblox                               # opens the mail program
```

Then ask your agent: *"What is new in my mail? Write a reply to Ann."*

To look at postblox without an account, run `just demo` in a copy of this
repository. It uses invented mail, and nothing leaves your computer.

### Accounts

| Provider | What to use |
|---|---|
| Gmail | An [app password](https://myaccount.google.com/apppasswords), or your own Google client with `--google-client FILE` |
| Fastmail, iCloud, Yahoo | An app password |
| Proton Mail | [Proton Mail Bridge](https://proton.me/mail/bridge) with its password. The first try shows the fingerprint of the Bridge certificate; run the command again with `--fingerprint` |
| Others | `--imap HOST:PORT --smtp HOST:PORT` |

Microsoft accounts do not work, because Microsoft does not accept passwords.

## For you

`postblox` opens the mail program. Press `?` for the keys of the page that you
see, and `:` to find a command by its name.

| Keys | |
|---|---|
| `enter` `q` | open, back |
| `r` `R` `f` `c` | reply, reply to everybody, forward, write |
| `e` `d` `m` `!` | archive, trash, move, spam |
| `U` | unsubscribe from the mailing list of an open message |
| `x` `z` | select more than one; undo, or stop a message that you just sent |
| `l` | open a link: you see the full address first |
| `o` `S` | see the files of a message, save all of them |
| `/` | search: `from:ann is:unread after:7d "exact words" -without` |
| `g` | go to a folder, the drafts, new senders, rules, or the activity of agents |
| `A` | go to the requests of agents |

![A picture that came with a message](assets/picture.png)

The page of a file shows text and pictures (PNG, JPEG, GIF and WebP), and `n` and
`p` go to the next and the previous file. kitty, Ghostty, iTerm2, WezTerm and
terminals with Sixel show the real picture. Other terminals, and tmux, show it
with colored blocks. Pictures on the internet are never loaded, because they tell
the sender that you read the mail.

To attach files, press `ctrl-a` in the composer, or drop them on the terminal.

A new address with a name that you know, or with a site such as `paypa1.com`, has
the mark `[check]`. The message says whom it looks like.

Each message waits 10 seconds before it goes out, also a message of an agent. The
bottom line shows it, and `z` stops it: it is a draft again. Change the time with
`undo_seconds` in the settings.

When an agent waits for your approval, postblox rings the bell. It also tells the
terminal with the [Program Status
Protocol](https://superlogical.com/rex/docs/build/program-status). A terminal that
knows it, such as kitty 0.50, can mark the tab or show a notification. The message
has the name of the agent and not the content of the mail.

## For agents

`postblox setup claude` and `postblox setup codex` add the MCP server to your
agent. For another agent, use the command `postblox mcp`.

Codex also asks by itself before some tools, such as `send`. If the question of
postblox is enough for you, add this to `~/.codex/config.toml`:

```toml
[mcp_servers.postblox.tools.send]
approval_mode = "approve"
```

The same tools are commands, for agents with a shell and for scripts. They print
JSON, and they follow the same rules:

```sh
postblox search 'from:ann is:unread'
postblox read MESSAGE_ID --thread
postblox read MESSAGE_ID --links                # where the links go
postblox attachment ATTACHMENT_ID               # the path of the file, and its text
postblox draft --reply-to MESSAGE_ID --text 'Friday is fine.'
postblox send DRAFT_ID                          # {"status":"pending_approval",...}
postblox approval APPROVAL_ID --wait-seconds 50 # what you decided
postblox watch --once                           # waits for the next new message
```

Over MCP, the agent also sees a picture as a picture.

Exit codes: 0 done, 1 failed, 2 wrong arguments, 3 not found, 4 not allowed,
5 the mail server failed.

### What agents may do

| | Without a rule |
|---|---|
| `read`, `draft` | allowed |
| `change` (marks, archive, move), `delete` (trash), `send` | needs your approval |

Change this on the rules page (`g`, then "Rules for agents"):

```
allow|ask|deny  read|draft|change|delete|send  [to ADDRESS] [by AGENT] [in ACCOUNT]
deny read  [with ADDRESS] [subject "TEXT"] [by AGENT] [in ACCOUNT]
```

The strictest rule wins. `*` stands for any text in an address, and commas
separate addresses. Every recipient must be allowed. One request of an agent has
100 messages or fewer, so that you can see each of them. Agents can not delete
for ever, add accounts, change rules, or approve. An agent can ask to unsubscribe
from a mailing list, but no rule allows that: you see the address and decide.

Hide mail from agents with the second form: `deny read with *@bank.example`, or
`deny read subject "salary review"`. It hides each message from, to or in copy to
the address, or with the text in its subject. For an agent, this mail does not
exist. `h` in a conversation writes this rule for the sender. While such a rule
holds for an agent, it can not use SQL.

Mail is written by other people, and it can try to give orders to your agent.
postblox removes the usual kinds of hidden text and all control characters, marks
the text as data, and shows new senders to you and to the agent. Read
[SECURITY.md](SECURITY.md) for what this does not protect.

## Settings

Most people need none. See [`postblox.toml.example`](postblox.toml.example).

| What | Where | Other place |
|---|---|---|
| Settings | `~/.config/postblox/postblox.toml` | `POSTBLOX_CONFIG` |
| Mail | `~/.local/share/postblox/postblox.db` | `POSTBLOX_DB` |
| Files of messages | `attachments` beside the mail | `POSTBLOX_ATTACHMENTS` |
| Socket | `$XDG_RUNTIME_DIR/postblox/postblox.sock` | `POSTBLOX_SOCKET` |
| Log | `postbloxd.log` beside the mail | |
| Passwords | the keyring of the system | |

These are the places on Linux; macOS uses `~/Library/Application Support`.
`postblox doctor` shows the places and checks each account.

## How it works

```
 mail program ──┐
 command line ──┼── socket ── daemon ──┬── IMAP and SMTP servers
 MCP server   ──┘                      └── SQLite
```

One background process (the daemon) has the accounts, the passwords and the
rules. The first command starts it, and `postblox stop` ends it. All other parts
talk to it, so a rule is the same for each of them.

## Help to build it

Read [CONTRIBUTING.md](CONTRIBUTING.md). `just check` runs the checks,
`just test-mail-server` runs the tests with a real mail server.

## License

[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), as you choose. If you send a
contribution, you offer it under both licenses, without other conditions.
